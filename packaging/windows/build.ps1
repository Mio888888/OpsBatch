# Build dist\OpsBatch-<version>-windows-<arch>-setup.exe (Inno Setup 6 required: https://jrsoftware.org/isinfo.php).
#
#   powershell -File packaging\windows\build.ps1
#
# Optional environment: OPSBATCH_FEATURES (real-vault for production), WINDOWS_CODESIGN_CERT_PATH /
# WINDOWS_CODESIGN_CERT_PASSWORD or WINDOWS_CODESIGN_CERT_THUMBPRINT (Authenticode; unsigned when absent).
$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$version = if ($env:OPSBATCH_VERSION) { $env:OPSBATCH_VERSION } else { (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value }
if ($version -notmatch '^\d+\.\d+\.\d+([+-][0-9A-Za-z.-]+)?$') {
  throw "Invalid SemVer version format: $version"
}
$arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'aarch64' } else { 'x86_64' }
$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force -Path $dist | Out-Null

# 默认启用 real-vault 防止误打出内存桩测试包；仅允许显式设置 OPSBATCH_DEV_VAULT=1 跳过。
$features = @()
if ($env:OPSBATCH_DEV_VAULT -eq '1') {
  if ($env:OPSBATCH_FEATURES) { $features = @('--features', $env:OPSBATCH_FEATURES) }
  else { Write-Warning 'OPSBATCH_DEV_VAULT=1 set - building WITHOUT real-vault (isolated -dev data directory).' }
} else {
  $featureList = if ($env:OPSBATCH_FEATURES) { $env:OPSBATCH_FEATURES } else { 'real-vault' }
  $tokens = ($featureList -split '[\s,]+') | Where-Object { $_ -ne '' }
  if ($tokens -notcontains 'real-vault') {
    throw 'real-vault feature is required for packaging (set OPSBATCH_DEV_VAULT=1 only for local dev builds).'
  }
  $features = @('--features', $featureList)
}

Push-Location $root
try {
  cargo build --release --locked -p opsbatch @features
  if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
} finally { Pop-Location }

# Authenticode is opt-in unless OPSBATCH_REQUIRE_CODESIGN=1.
$signing = [bool]($env:WINDOWS_CODESIGN_CERT_PATH -or $env:WINDOWS_CODESIGN_CERT_THUMBPRINT)
if (-not $signing) {
  if ($env:OPSBATCH_REQUIRE_CODESIGN -eq '1') { throw 'OPSBATCH_REQUIRE_CODESIGN=1 set, but no Windows signing certificate or thumbprint was configured.' }
  Write-Warning 'Windows Authenticode signing skipped: set WINDOWS_CODESIGN_CERT_PATH or WINDOWS_CODESIGN_CERT_THUMBPRINT to sign release artifacts.'
}

$exe = Join-Path $root 'target\release\opsbatch.exe'
if ($signing) { & (Join-Path $PSScriptRoot 'sign.ps1') $exe }

$iscc = (Get-Command iscc.exe -ErrorAction SilentlyContinue).Source
if (-not $iscc) { $iscc = Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe' }
if (-not (Test-Path $iscc)) { throw 'ISCC.exe (Inno Setup 6) not found' }
& $iscc "/DVersion=$version" "/DArch=$arch" "/DSourceDir=$(Join-Path $root 'target\release')" "/DOutputDir=$dist" (Join-Path $PSScriptRoot 'opsbatch.iss')
if ($LASTEXITCODE -ne 0) { throw 'iscc failed' }

$installer = Join-Path $dist "OpsBatch-$version-windows-$arch-setup.exe"
if ($signing) { & (Join-Path $PSScriptRoot 'sign.ps1') $installer }
Write-Output $installer
