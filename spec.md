## Spec

`wasmedgeup` will be a self-contained and static binary written in Rust that can:

1. **Install** and **remove** specific versions of the WasmEdge runtime.
2. **List** available WasmEdge runtime versions.
3. **Install**, **list**, and **remove** WasmEdge plugins.
4. Handle cross-OS and cross-architecture detection automatically, unless overridden by explicit flags.
5. Use checksum to ensure safe downloads.

### WasmEdge runtime

#### Commands

wasmedgeup should have the following commands:

1. `install`: Installs a specified (or latest) WasmEdge runtime version.
2. `list`: Lists installed WasmEdge versions (or remote releases with `--remote`).
3. `use`: Switches to a specified WasmEdge runtime version installed on this machine.
4. `remove`: Uninstalls a specific version of WasmEdge from the system, removing installed files.
5. `help`: Shows a usage overview or help message for each subcommand.

##### Command `Install`

###### Arguments

1. `install latest`: Installs the latest WasmEdge released version.
2. `install <specific version, e.g. 0.14.1>`: Installs the specified version, e.g. `0.14.1`, `0.14.1-rc.1`, etc.

###### Options

- `-p`, `--path`
  - Description: Set the installed location
  - Usage: `--path /usr/local`
  - Default: `$HOME/.wasmedge`
- `-t`, `--tmpdir`
  - Description: Set the temporary directory for staging downloaded assets
  - Usage: `--tmpdir /tmp`
  - Default: `/tmp`
- `-o`, `--os`
  - Description: Overwrite the OS detection. If omitted, `wasmedgeup` auto-detects.
  - Usage: `--os darwin`
  - Possible values: `linux`, `darwin` (macOS), `windows`, `ubuntu`.
- `-a`, `--arch`
  - Description: Select the runtime architecture. Fresh installs default to the host architecture. Reinstalls on Linux and macOS preserve the installed architecture.
  - Usage: `--arch aarch64`
  - Possible values: `x86_64`, `arm64`, `aarch64` (where `arm64` is synonymous with `aarch64`).

###### Linux release selection

For a fresh install, wasmedgeup picks the first published full runtime archive
in the following order for the target architecture. The
[release inventory](src/target/linux-releases.txt) groups the exact tags in
[the release matrix](https://github.com/WasmEdge/wasmedgeup/issues/423).
Other tags use the files published on GitHub. If the metadata API returns 403
or 429, the installer checks the release download URLs in the same order.
This also applies to prereleases.

| Target | Build preference |
| --- | --- |
| Ubuntu 20.04+ on x86_64 | `ubuntu20.04`, `manylinux2014`, `manylinux_2_28` |
| Ubuntu 20.04+ on ARM64 | `manylinux2014`, `manylinux_2_28`, `ubuntu20.04` |
| Other Linux or explicit `--os linux` | `manylinux2014`, `manylinux_2_28` |
| Explicit `--os ubuntu` | `ubuntu20.04` |

A version keeps its full platform key, including the architecture, in
`versions/<version>/.wasmedgeup-platform`. This includes cross-target installs
on Linux, such as `--os darwin --arch aarch64`. Reinstalling preserves this key.
To change builds or architectures, choose a new `--path` or remove the version
and install it again. Removing a version also removes its plugins.

Linux installations without a valid key appear as `legacy installation` in
`wasmedgeup list`. They can still be used or removed. Choose a fresh install
for plugin listing, plugin installation, or reinstallation.

Runtime and plugin installs require a matching entry in the release's
`SHA256SUM` by default. Some older releases lack checksums. Only use
`--no-verify` if you accept the risk of skipping integrity verification.
The flag leaves platform and version checks in place.

###### macOS runtime architecture

On macOS, the installer records `darwin_arm64` or `darwin_x86_64` in
`versions/<version>/.wasmedgeup-platform`. Both `plugin list` and
`plugin install` use the installed runtime's architecture. For example, on
Apple Silicon, an Intel runtime installed with `--arch x86_64` uses Intel
plugins. Reinstalling that version without `--arch` keeps it on x86_64.
To change architectures, use a new `--path` or remove the version and its
plugins before reinstalling.

For older installations without a platform record, wasmedgeup reads the
Mach-O header of `bin/wasmedge`. Plugin commands leave the record untouched.
Reinstalling saves the detected architecture. If the executable does not
identify a single supported architecture, use a fresh install path.

##### Command `List`

Lists installed WasmEdge versions under the target directory. The current active version is marked with `<- current`.

Options

- `-r`, `--remote`
  - Description: Show remote WasmEdge releases from GitHub instead of installed versions.
  - Default: off
- `-a`, `--all`
  - Description: When used with `--remote`, include pre-release versions (alpha, beta, rc).
  - Default: off
- `-p`, `--path`
  - Description: Set the installed location to inspect for local versions
  - Usage: `--path /usr/local`
  - Default: `$HOME/.wasmedge`

##### Command `Use`

Switches to a specified WasmEdge runtime version already installed on this machine. This updates the symlinks in the target directory to point to the selected version.

Arguments

1. `use <specific version, e.g. 0.15.0>`: Switches the current version to the specified installed version.

Options

- `-p`, `--path`
  - Description: Set the installed location
  - Usage: `--path /usr/local`
  - Default: `$HOME/.wasmedge`

##### Command `Remove`

Uninstalls WasmEdge versions from the system.

Arguments

1. `remove <specific version, e.g. 0.15.0>`: Uninstalls the specified installed version.

Options

- `--all`
  - Description: Remove all installed versions and configuration under the target directory.
- `-p`, `--path`
  - Description: Set the installed location
  - Usage: `--path /usr/local`
  - Default: `$HOME/.wasmedge`

#### Global Options

1. `-V`, `--version`: Prints wasmedgeup installer version (not the runtime)
2. `-v`, `--verbose`: Enables verbose output (can be supplied multiple times to increase verbosity level, e.g. `-vv`)
3. `-q`, `--quite`: Disables progress output

#### Internal Behavior / OS & ARCH Detection

When no OS or ARCH flags are provided, `wasmedgeup` should detect the operating systems and the architectures automatically.

1. ARCH: "x86_64", "arm64", "aarch64". Please note that "arm64" equals "aarch64".
2. OS: Typically one of "Ubuntu", "Linux" (generic for most distributions besides Ubuntu), "Darwin" (macOS), "Windows"

If ARCH and OS are not matched to the above list, `wasmedgeup` should raise an error and refuse to proceed.

#### Examples

```bash
# List versions
$ wasmedgeup list
0.15.0 <- latest
0.14.1
0.14.1-rc.1
0.14.1-beta.2
0.14.1-alpha.3
0.14.0
0.13.5

# Install latest
$ wasmedgeup install latest
... installing 0.15.0

# Install a specific version
$ wasmedgeup install 0.13.5
... installing 0.13.5

# Override OS and ARCH
$ wasmedgeup install 0.15.0 -p /usr/local -t /tmp -o darwin -a aarch64
... installing 0.15.0 with the following config: (Darwin, aarch64) to /usr/local via /tmp

# Ubuntu + x86_64
$ wasmedgeup install latest --path /usr/local --tmpdir /tmp --os ubuntu --arch x86_64
... installing latest(0.15.0) with the following config: (Ubuntu, x86_64) to /usr/local via /tmp
```

### WasmEdge plugins

Just as with the runtime installation, `wasmedgeup` should manage plugins in a uniform way.

#### Commands `plugin`

1. `install`: Installs the specific WasmEdge plugins.
2. `list`: Lists all available WasmEdge plugins according to the installed WasmEdge runtime version
3. `remove`: Uninstalls the specific WasmEdge plugins

##### Command `install`

Use `wasmedgeup plugin install <name>...` for the latest installed runtime
under `--path` (default `$HOME/.wasmedge`). Select a particular installed version
with `--runtime`. Every explicit `name@version` must match that runtime.
The installer checks all requested versions before downloading any plugins.

Linux plugins must have the exact platform key recorded for the runtime.
For example, a `manylinux2014_aarch64` installation requires plugin archives
with that same suffix. The installer writes the shared libraries
under `versions/<version>/plugin`.

##### Command `remove`

Just remove the installed plugins.

1. `remove package`: Remove the given plugin, e.g. `wasi-nn-ggml`
2. `remove package_1 package_2 ...`: Remove multiple given plugins, split by space
3. `remove package@version`: remove the given plugin with specific version

##### Command `list`

On Linux, `plugin list` uses the same installation and platform as
`plugin install`. Use `--runtime` with an uninstalled version to preview the
default platform.

On all platforms, `plugin list` marks a published plugin as
`unverified (requires --no-verify)` if the release lacks `SHA256SUM` or a
valid checksum for that exact archive. Use `--name` to filter by plugin
name or `--all` to include names published only for other platforms.
A published archive can still require additional host libraries.

```sh
wasmedgeup install 0.14.1 --path "$HOME/wasmedge-old"
wasmedgeup plugin list --path "$HOME/wasmedge-old"
wasmedgeup plugin install wasi_crypto@0.14.1 --path "$HOME/wasmedge-old"
```

#### Proposed plugin manifests

The following examples describe a possible future scheme for independently versioned plugins.

Assuming there are two repositories called `wasmedge/cpp_plugins` and `wasmedge/rust_plugins`.
Both of them provide a branch or tag called `latest`. So the installer can always retrieve the list via the following two links:

1. `https://github.com/WasmEdge/cpp_plugins/releases/download/latest/version.json`
2. `https://github.com/WasmEdge/rust_plugins/releases/download/latest/version.json`

The content of these version.json provide:

```json
{
   "maintained": ["0.14.1", "0.15.0"]
   "deprecated": ["0.13.0", "0.13.1", "0.13.2", "0.13.3", "0.13.4", "0.13.5", "0.14.0"]
}
```

Assuming we will have the following branches/tags called `<wasmedge_runtime_versions>`. So the installer can always retrieve the plugin information via the following links:

1. `https://github.com/WasmEdge/cpp_plugins/releases/download/0.15.0/version.json`
2. `https://github.com/WasmEdge/rust_plugins/releases/download/0.14.1/version.json`

The content of these version.json provide:

```json
{
    "<plugin_name>": {
        "<version>": {
            "deps": []
            "platform": [
                "manylinux_2_28_x86_64",
                "manylinux_2_28_aarch64",
                "ubuntu20_04_x86_64",
                "ubuntu20_04_aarch64",
                "darwin_x86_64",
                "darwin_arm64",
                "windows_x86_64"
            ]
        },
        "<version>": {
            "deps": []
            "platform": [
                "manylinux_2_28_x86_64",
                "manylinux_2_28_aarch64",
                "ubuntu20_04_x86_64",
                "ubuntu20_04_aarch64",
                "darwin_x86_64",
                "darwin_arm64",
                "windows_x86_64"
            ]
        }
    },
    "wasi-nn-ggml": {
        "0.1.18": {
            "deps": []
            "platform": [
                "manylinux_2_28_x86_64",
                "manylinux_2_28_aarch64",
                "ubuntu20_04_x86_64",
                "ubuntu20.04_x86_64",
                "ubuntu20_04_aarch64",
                "windows_x86_64"
            ]
        }
    }
}
```

Assuming the plugin assets has their own release tag like the following format:

1. `https://github.com/WasmEdge/cpp_plugins/releases/download/<plugin_name>-<wasmedge_runtime_version>-<plugin_version>`
2. `https://github.com/WasmEdge/rust_plugins/releases/download/<plugin_name>-<wasmedge_runtime_version>-<plugin_version>`

So the installer can access these assets via composing the link:

1. `https://github.com/WasmEdge/cpp_plugins/releases/download/wasi-nn-ggml-0.15.0-0.1.18`
2. `https://github.com/WasmEdge/rust_plugins/releases/download/wasi-xxx-0.14.1-0.6.4`

##### Examples for the proposed manifest format

```bash
# List plugins, assuming installed wasmedge 0.15.0, os is Darwin, and arch is aarch64
wasmedgeup plugin list
wasi-nn-ggml 0.1.18
wasi-nn-ggml 0.1.19
wasi-windows-ext 0.2.0 [Not compatible, provides (Windows, x86_64)]
...

# Install plugins
wasmedgeup plugin install wasmedge-tensorflow-lite # WasmEdge TensorFlow Lite plugin
wasmedgeup plugin install wasmedge-image@0.2.0 # WasmEdge Image plugin
wasmedgeup plugin install wasi-nn-ggml wasi-nn-whisper # WasmEdge WASI NN plugins

# Remove plugins
wasmedgeup plugin remove wasmedge-tensorflow-lite
wasmedgeup plugin remove wasmedge-image@0.2.0
wasmedgeup plugin remove wasi-nn-ggml wasi-nn-whisper
```
