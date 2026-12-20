<!-- aliases: clean, cache -->
# gc

Automatic granular cleanup policy (honored only in `~/.config/malm/config.toml`).

## Fields

| Field | Type | Description |
| --- | --- | --- |
| `enabled` | `boolean` | Enable background GC checks after `malm` commands (default: `false`) |
| `interval` | `duration` | Minimum time between auto-GC runs (e.g. `"24h"`, `"7d"`) |
| `stale` | `boolean` | Remove superseded or deleted project env caches and GC roots |
| `ephemeral_older_than` | `duration` | Remove `malm shell` / `malm x` caches older than this duration |
| `older_than` | `duration` | Remove any cached env older than this duration |
| `index_older_than` | `duration` | Expire cached backend index files older than this duration |
| `nix_gc` | `boolean` | Run `nix-collect-garbage` after pruning GC roots |
| `ignore_repos` | `string[]` | Repo paths protected from automatic cleanup |
| `include_repos` | `string[]` | Restrict automatic cleanup to these repo paths (when non-empty) |
| `[[gc.rules]]` | `array` | Per-path overrides: `{ path = "/tmp", older_than = "1d", ignore = false }` |

## Example

```toml
[gc]
enabled = true
interval = "24h"
stale = true
ephemeral_older_than = "7d"
older_than = "30d"
index_older_than = "14d"
nix_gc = false
ignore_repos = ["~/Projects/malm"]

[[gc.rules]]
path = "/tmp"
older_than = "1d"
```
