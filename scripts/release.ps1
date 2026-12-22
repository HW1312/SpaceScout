# Builds SpaceScout and publishes it as a GitHub release. Running apps update themselves to it.
# Usage: raise the version in Cargo.toml, commit, then run: pwsh scripts/release.ps1
param([switch]$BuildOnly)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-Location (Join-Path $PSScriptRoot '..')

$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(\d+\.\d+\.\d+)"').Groups[1].Value
if (-not $version) { throw 'No version found in Cargo.toml' }

# Static C runtime: runs on PCs without the Visual C++ redistributable.
# Path remapping: keeps the builder's user name out of the exe.
$env:RUSTFLAGS = "-C target-feature=+crt-static --remap-path-prefix=$env:USERPROFILE=~"
# Own target folder, so a running target\release\spacescout.exe does not block the build.
# Always relink: Cargo would keep an exe that another checkout built into the same folder.
cargo clean --release --package spacescout --target-dir target/dist
cargo build --release --locked --target-dir target/dist

$out = 'target/dist/upload'
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item target/dist/release/spacescout.exe "$out/SpaceScout.exe"
# A wrong version inside the exe would make every installed app update again and again.
$text = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes((Resolve-Path "$out/SpaceScout.exe")))
if (-not $text.Contains("SpaceScout/$version")) { throw "The built exe is not version $version" }
$hash = (Get-FileHash "$out/SpaceScout.exe" -Algorithm SHA256).Hash.ToLower()
Set-Content "$out/SpaceScout.exe.sha256" "$hash  SpaceScout.exe"
"Built v$version ($hash)"
if ($BuildOnly) { return }

if (git status --porcelain) { throw 'Uncommitted changes' }
cargo test --locked
git push
gh release create "v$version" "$out/SpaceScout.exe" "$out/SpaceScout.exe.sha256" `
    --title "SpaceScout v$version" --generate-notes --target (git rev-parse HEAD)
