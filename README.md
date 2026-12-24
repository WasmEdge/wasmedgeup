# WasmEdgeUp

`wasmedgeup` is a command-line tool for managing WasmEdge runtime installations and plugins across different operating systems and architectures.

## Features

- **Install** and **remove** specific versions of the WasmEdge runtime
- **List** available WasmEdge runtime versions
- **Install**, **list**, and **remove** WasmEdge plugins
- Automatic cross-OS and cross-architecture detection
- Checksum verification for secure downloads

## Installation

### Option 1: Install from crates.io

If you have the Rust toolchain installed ([rustup.rs](https://rustup.rs)):

```sh
cargo install wasmedgeup
```

### Option 2: Pre-built binaries

Download a pre-built binary from the [GitHub releases page](https://github.com/WasmEdge/wasmedgeup/releases).

Linux GNU builds require glibc 2.28 or newer; musl builds are static.

| Target | OS | Arch |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | Linux | x86_64 |
| `x86_64-unknown-linux-musl` | Linux | x86_64 (static) |
| `aarch64-unknown-linux-gnu` | Linux | ARM64 |
| `aarch64-unknown-linux-musl` | Linux | ARM64 (static) |
| `x86_64-apple-darwin` | macOS | x86_64 |
| `aarch64-apple-darwin` | macOS | Apple Silicon |
| `x86_64-pc-windows-msvc` | Windows | x86_64 |

**Intel Macs:** `wasmedgeup` still runs on Intel Macs, but [WasmEdge stopped publishing macOS x86_64 packages](https://github.com/WasmEdge/WasmEdge/pull/5811).
Run `wasmedgeup install 0.18.1` for the last stable release. The only later builds available are `0.18.2-rc.1`, `0.18.2-rc.2`, and `0.19.0-alpha.1`.

```sh
# Example for Linux x86_64
curl -LO https://github.com/WasmEdge/wasmedgeup/releases/latest/download/wasmedgeup-x86_64-unknown-linux-gnu.tgz
tar xzf wasmedgeup-x86_64-unknown-linux-gnu.tgz
```

Releases after v0.3.0 include a `SHA256SUM` file with the SHA-256 checksum of each archive. To verify a downloaded archive, run the following in the same directory. The archive is verified only if the output includes `<archive>: OK`.

```sh
curl -fLO https://github.com/WasmEdge/wasmedgeup/releases/latest/download/SHA256SUM
sha256sum --ignore-missing -c SHA256SUM            # Linux
shasum -a 256 --ignore-missing -c SHA256SUM        # macOS
```

On macOS, use `shasum`: the `sha256sum` shipped with macOS reports success even when no archive was verified.

On Windows, in PowerShell:

```powershell
curl.exe -fLO https://github.com/WasmEdge/wasmedgeup/releases/latest/download/SHA256SUM
$archive = "wasmedgeup-x86_64-pc-windows-msvc.tgz"
$expected = (Select-String -Path SHA256SUM -Pattern ("^([0-9a-f]{64})  " + [regex]::Escape($archive) + "$")).Matches.Groups[1].Value
if ($expected -and (Get-FileHash -Algorithm SHA256 $archive).Hash -eq $expected) { "${archive}: OK" } else { Write-Error "${archive}: FAILED" }
```

### Option 3: Build from source

Only the latest stable Rust toolchain is supported. The project does not maintain a fixed minimum supported Rust version.

```sh
git clone https://github.com/WasmEdge/wasmedgeup.git
cd wasmedgeup
cargo build --release
```

The binary will be at `target/release/wasmedgeup`. Move it somewhere on your `PATH` to use it.

## Usage

Please refer to the [specification](spec.md) for detailed usage instructions.

## Release Process

Releases are automated via [Knope](https://knope.tech) and GitHub Actions.

1. **Push to `master`** — the `prepare-release` workflow runs `knope prepare-release`, which:
   - Scans conventional commits since the last release
   - Bumps the version in `Cargo.toml` / `Cargo.lock`
   - Updates `CHANGELOG.md`
   - Opens (or updates) a PR from the `release` branch to `master`

2. **Verify the release candidate** — after Knope pushes a new candidate, `prepare-release` dispatches the Rust workflow on `release`. Before merging, check that the run for the current commit passed. As on code PRs, it builds all seven release archives, checks the GNU glibc baseline, runs native tests and smoke-tests the unpacked native binaries. Validation artifacts are available for three days.

3. **Merge the release PR** — the `release` workflow uses the same builder to rebuild the archives from the merged commit. It publishes only artifacts from that run, with their `SHA256SUM` file, via `knope release`, then publishes the crate to crates.io.

If a push contains no releasable changes (e.g. `chore(deps):` bumps only), the prepare-release step exits gracefully and no PR is created.

### Prerequisites

- Allow GitHub Actions to create pull requests. Release preparation uses `GITHUB_TOKEN` to push the candidate and open the PR. A separate job dispatches validation without a personal access token.
- **Trusted publishing** configured on crates.io for the `wasmedgeup` crate (no secret needed — uses GitHub OIDC).

## License

This project is licensed under the Apache License 2.0 - see the [LICENSE](LICENSE) file for details.
