param([string]$Destination = (Join-Path $PSScriptRoot '..\dist\package-cpu'), [ValidateSet('x64', 'arm64')][string]$Arch = 'x64',
      [string]$Channel = $(if ($env:HAAS_CHANNEL) { $env:HAAS_CHANNEL } else { 'stable' }),
      [string]$Build = $(if ($env:HAAS_BUILD) { $env:HAAS_BUILD } else { Get-Date -Format 'yyyyMMdd-HHmm' }),
      [string]$Source = $(if ($env:HAAS_SOURCE) { $env:HAAS_SOURCE } else { '' }))
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$root = Split-Path $PSScriptRoot -Parent
$dist = Join-Path $root 'dist\haas-cpu'
$label = 'x64'
$readme = 'README-Haas-CPU.txt'
if ($Arch -eq 'arm64') {
    $dist = Join-Path $root 'dist\haas-cpu-arm64'
    $label = 'arm64'
    $readme = 'README-Haas-CPU-ARM64.txt'
}
foreach ($file in @('hex.exe', 'speech.exe', 'speech.dll')) {
    if (!(Test-Path (Join-Path $dist $file))) { throw "dist\haas-cpu\$file is missing; run scripts/build-haas-cpu.ps1 first." }
}
$versionOutput = (& (Join-Path $dist 'hex.exe') --version | Out-String)
if ($LASTEXITCODE) { throw 'CPU hex.exe --version failed.' }
# The version is the first token that looks like one ("hex 3.3.0", or
# "hex 0.0.0-dev-<run>" on a dev build). It is NOT the last token: local
# builds (HEX_LOCAL_BUILD=1, which the Haas builds set) print a long
# version that appends "Local build", "updates off" and the commit after
# the version, and taking the last token stamps the marker with the
# commit, which haas-upgrade cannot order against real versions.
$version = (@($versionOutput -split '\s+') | Where-Object { $_ -match '^[0-9]+\.[0-9]+\.[0-9]+' } | Select-Object -First 1)
if (!$version -or ($version -notmatch '^[0-9A-Za-z][0-9A-Za-z.+_-]{0,127}$')) { throw "Unexpected version '$version'." }

$name = "Hex-Haas-$version-windows-$label-cpu"
$stage = Join-Path $Destination $name
Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage | Out-Null
foreach ($file in @('hex.exe', 'speech.exe')) {
    Copy-Item (Join-Path $dist $file) $stage -Force
}
Copy-Item (Join-Path $dist '*.dll') $stage -Force
Copy-Item (Join-Path $root 'LICENSE') $stage -Force
Copy-Item (Join-Path $root "packaging\haas\$readme") $stage -Force
# Build marker for `hex haas-upgrade`: the client reads haas-build.json next
# to hex.exe to learn its variant, channel and build; the publish job reads
# the sidecar copy left in $Destination to compose the release manifest.json.
$variant = if ($Arch -eq 'arm64') { 'arm64' } else { 'cpu' }
$marker = [ordered]@{
    product = 'hex-haas'
    variant = $variant
    channel = $Channel
    version = $version
    build   = $Build
    source  = $Source
} | ConvertTo-Json
Set-Content -Path (Join-Path $stage 'haas-build.json') -Value $marker -Encoding utf8NoBOM
Set-Content -Path (Join-Path $Destination 'haas-build.json') -Value $marker -Encoding utf8NoBOM
$zip = Join-Path $Destination "$name.zip"
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -Force
Remove-Item $stage -Recurse -Force

$sha = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLowerInvariant()
$sums = Join-Path $Destination 'SHA256SUMS'
@("$sha  $name.zip") | Set-Content $sums -Encoding ascii
if ($Arch -eq 'x64') {
    @(
        "Hex Haas $version - Windows x64 CPU (unofficial fork build)",
        '',
        '- CPU inference: no Vulkan GPU driver or vulkan-1.dll required.',
        '- Requires AVX2 (Haswell / Excavator or newer); CPU inference is slower.',
        '- hex.exe with the Haas-ja-v1.5 speech.cpp backend (speech.cpp v0.20.0 included).',
        "- No code signature: verify $name.zip against SHA256SUMS before running.",
        '- SmartScreen may warn on first launch; see README-Haas-CPU.txt inside the zip.',
        '- The Haas model is not included; download it from the model picker at first run.'
    ) | Set-Content (Join-Path $Destination 'RELEASE-NOTES.md') -Encoding utf8NoBOM
} else {
    @(
        "Hex Haas $version - Windows ARM64 CPU (unofficial fork build)",
        '',
        '- Native ARM64 (aarch64) build: no x86 emulation, no AVX2 requirement.',
        '- CPU inference: no Vulkan GPU driver or vulkan-1.dll required.',
        '- Requires Windows 11 on an ARM64 PC (Snapdragon X / Surface and similar).',
        '- CPU inference is slower than the x64 GPU build.',
        '- hex.exe with the Haas-ja-v1.5 speech.cpp backend (speech.cpp v0.20.0 included).',
        "- No code signature: verify $name.zip against SHA256SUMS before running.",
        '- SmartScreen may warn on first launch; see README-Haas-CPU-ARM64.txt inside the zip.',
        '- The Haas model is not included; download it from the model picker at first run.'
    ) | Set-Content (Join-Path $Destination 'RELEASE-NOTES.md') -Encoding utf8NoBOM
}
Write-Output "$zip"
Write-Output "  sha256: $sha"
