<!-- aliases: clean -->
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
| `artifacts` | `boolean` | Sweep stale repo build artifact dirs (e.g. `target/`); requires an age limit or `--all` |
| `artifact_dirs` | `string[]` | Artifact directory names to sweep (defaults to `["target"]`) |
| `artifact_older_than` | `duration` | Max idle age for artifact dirs (falls back to `older_than`) |
| `scan_dirs` | `string[]` | Extra workspace roots to scan for repos with artifact dirs |
| `shared_max_size` | `size` | Cap `<cache_dir>/shared` size (skips `sccache`), pruning oldest entries first |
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
artifacts = true
artifact_older_than = "14d"
scan_dirs = ["~/Projects"]
shared_max_size = "20G"
ignore_repos = ["~/Projects/malm"]

[[gc.rules]]
path = "/tmp"
older_than = "1d"
```
