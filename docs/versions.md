<!-- aliases: version, semver -->
# versions

Package version requirement and prefix-matching syntax used in CLI specs, `malm.toml`, and `malm.luau`.

## Fields

| Spec | Meaning | Description |
| --- | --- | --- |
| `latest` | floating | Latest available version in the backend index |
| `20` | major prefix | Latest `20.x.y` release |
| `20.11` | minor prefix | Latest `20.11.x` release |
| `20.11.1` | exact | Pin exact version `20.11.1` |
| `pkg@ver` | shorthand | Inline package and version spec (e.g. `malm use ripgrep@15.2`) |

## Example

```sh
malm use node@22 ripgrep@15.2 fd@latest
malm shell python@3.12
```
