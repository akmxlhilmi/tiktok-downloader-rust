# Publishes the version in Cargo.toml as a GitHub release, which Settings -> Updater -> "Update app"
# installs. First raise `version` in Cargo.toml, commit and push. Needs the GitHub CLI (gh), signed in.
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(.+?)"').Groups[1].Value
$head = git rev-parse HEAD
git fetch --quiet
if (git status --porcelain) { throw "Commit your changes first." }
if ($head -ne (git rev-parse '@{u}')) { throw "Push your commits first." }

# Keep this PC's user folder out of the public exe.
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=~"
cargo test --release
if ($LASTEXITCODE -ne 0) { throw "tests failed" }
cargo build --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$exe = "target\release\tiktok-downloader.exe"
(Get-FileHash $exe -Algorithm SHA256).Hash | Set-Content "$exe.sha256" -Encoding ascii
gh release create "v$version" $exe "$exe.sha256" --target $head --title "v$version" --generate-notes
if ($LASTEXITCODE -ne 0) { throw "publishing v$version failed" }
