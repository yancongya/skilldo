$ErrorActionPreference = "Stop"
# PowerShell 5.1 defaults to TLS 1.0/1.1 on some systems; GitHub requires TLS 1.2.
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$repo = if ($env:SKILLDO_REPO) { $env:SKILLDO_REPO } else { "yancongya/skilldo" }
$installDir = if ($env:SKILLDO_INSTALL_DIR) { $env:SKILLDO_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "SkillDo\bin" }
$provider = $null
$drive = $null
$resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($installDir, [ref]$provider, [ref]$drive)
if ($provider.Name -ne "FileSystem") { throw "Choose a filesystem installation directory." }
$installDir = [IO.Path]::GetFullPath($resolved).TrimEnd('\', '/')
$officialDefault = -not ($env:SKILLDO_INSTALL_DIR -or $env:SKILLDO_REPO -or $env:SKILLDO_DOWNLOAD_BASE)

function Test-NormalDirectoryChain {
  param([string]$Directory)
  $root = [IO.Path]::GetPathRoot($Directory)
  if (-not $root) { throw "Expected an absolute directory." }
  if ($root.Length -ge $Directory.Length) { return $true }
  $current = $root
  foreach ($name in ($Directory.Substring($root.Length) -split '[\\/]')) {
    $current = Join-Path $current $name
    try {
      $item = Get-Item -LiteralPath $current -Force -ErrorAction Stop
    } catch [System.Management.Automation.ItemNotFoundException] {
      return $false
    }
    if (-not $item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
      throw "Install path is not a normal directory: $current. Nothing was replaced."
    }
  }
  return $true
}

function Assert-EmptyInstallDirectory {
  param([string]$Directory, [string]$StageName = "")
  $root = [IO.Path]::GetPathRoot($Directory)
  if (-not $root -or $root.Length -ge $Directory.Length) { throw "Choose a dedicated SkillDo installation directory, not a drive root." }
  if (-not (Test-NormalDirectoryChain -Directory $Directory)) { return }
  $occupied = Get-ChildItem -LiteralPath $Directory -Force -ErrorAction Stop |
    Where-Object { $_.Name -cne $StageName } | Select-Object -First 1
  if ($occupied) {
    throw "SkillDo installation directory is not empty; nothing was replaced. Update through the existing installation channel. For a standard standalone install, use 'skilldo self-update --claim' if supported and signed."
  }
}

function Publish-StandaloneCli {
  param([string]$Binary, [string]$Directory)
  Assert-EmptyInstallDirectory -Directory $Directory
  [IO.Directory]::CreateDirectory($Directory) | Out-Null
  Assert-EmptyInstallDirectory -Directory $Directory
  $stageName = ".skilldo-install-$([guid]::NewGuid().ToString('N')).tmp"
  $stage = Join-Path $Directory $stageName
  $destination = Join-Path $Directory "skilldo.exe"
  $created = $false
  $source = [IO.File]::Open($Binary, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
  try {
    $staged = [IO.File]::Open($stage, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    $created = $true
    try {
      $source.CopyTo($staged)
      $staged.Flush($true)
    } finally {
      $staged.Dispose()
    }
    Assert-EmptyInstallDirectory -Directory $Directory -StageName $stageName
    # A same-directory move publishes the complete file and throws if the name is now taken.
    [IO.File]::Move($stage, $destination)
    $created = $false
  } finally {
    $source.Dispose()
    if ($created) { Remove-Item -LiteralPath $stage -Force -ErrorAction SilentlyContinue }
  }
}

# Do not contact the release service or start a download for an occupied install.
Assert-EmptyInstallDirectory -Directory $installDir
$arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
$asset = switch ($arch) {
  "X64" { "skilldo-cli-windows-x64.zip" }
  "Arm64" { "skilldo-cli-windows-arm64.zip" }
  default { throw "Unsupported Windows architecture: $arch" }
}
$base = if ($env:SKILLDO_DOWNLOAD_BASE) { $env:SKILLDO_DOWNLOAD_BASE.TrimEnd('/') } else { "https://github.com/$repo/releases/latest/download" }
$releasesUrl = "https://github.com/$repo/releases/latest"
$apiBase = "https://api.github.com/repos/$repo"
$apiHeaders = @{ "User-Agent" = "skilldo-installer"; "Accept" = "application/vnd.github+json" }
$downloadHeaders = @{ "User-Agent" = "skilldo-installer"; "Accept" = "application/octet-stream" }

# The release CDN can fail with 5xx even when api.github.com is reachable.
# Resolve asset ids up front so every download can fall back to the API asset endpoint.
$apiAssets = $null
if (-not $env:SKILLDO_DOWNLOAD_BASE) {
  try {
    $release = Invoke-RestMethod -Uri "$apiBase/releases/latest" -Headers $apiHeaders -TimeoutSec 30
    $apiAssets = $release.assets
  } catch {
    Write-Warning "GitHub API fallback unavailable: $($_.Exception.Message)"
  }
}

function Get-AssetFallbackUrl {
  param([string]$Name)
  if (-not $apiAssets) { return $null }
  $match = $apiAssets | Where-Object { $_.name -eq $Name } | Select-Object -First 1
  if (-not $match) { return $null }
  return "$apiBase/releases/assets/$($match.id)"
}

function Save-ReleaseAsset {
  param([string]$Name, [string]$OutFile, [string]$FallbackUrl)
  $urls = @("$base/$Name")
  if ($FallbackUrl) { $urls += $FallbackUrl }
  $lastError = $null
  foreach ($url in $urls) {
    for ($attempt = 1; $attempt -le 2; $attempt++) {
      try {
        $iwrParams = @{
          Uri = $url
          OutFile = $OutFile
          Headers = $downloadHeaders
          TimeoutSec = 60
        }
        if ($PSVersionTable.PSVersion.Major -lt 6) { $iwrParams.UseBasicParsing = $true }
        Invoke-WebRequest @iwrParams
        if ((Get-Item -LiteralPath $OutFile).Length -gt 0) { return }
      } catch {
        $lastError = $_
        if (Test-Path -LiteralPath $OutFile) { Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue }
      }
    }
  }
  throw "Failed to download '$Name' from the release CDN and the GitHub API asset endpoint. Last error: $($lastError.Exception.Message). You can download it manually from $releasesUrl"
}

$tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$tempName = "skilldo-cli-" + [guid]::NewGuid()
$tempDir = Join-Path $tempRoot $tempName
New-Item -ItemType Directory -Path $tempDir | Out-Null
try {
  $archive = Join-Path $tempDir $asset
  $checksum = "$archive.sha256"
  Save-ReleaseAsset -Name $asset -OutFile $archive -FallbackUrl (Get-AssetFallbackUrl $asset)
  Save-ReleaseAsset -Name "$asset.sha256" -OutFile $checksum -FallbackUrl (Get-AssetFallbackUrl "$asset.sha256")
  $expected = ((Get-Content $checksum -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
  $actual = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLowerInvariant()
  if ($expected -ne $actual) { throw "SHA-256 verification failed. Expected $expected, got $actual." }
  Write-Host "SHA-256 verified."
  $extracted = Join-Path $tempDir "extracted"
  Expand-Archive -LiteralPath $archive -DestinationPath $extracted
  $binary = Join-Path $extracted "skilldo.exe"
  if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) { throw "skilldo.exe was not found in the downloaded archive." }
  Publish-StandaloneCli -Binary $binary -Directory $installDir
  $userPath = [string][Environment]::GetEnvironmentVariable("Path", "User")
  if (($userPath -split ';') -notcontains $installDir) {
    [Environment]::SetEnvironmentVariable("Path", (($userPath.TrimEnd(';') + ';' + $installDir).TrimStart(';')), "User")
  }
  if (($env:Path -split ';') -notcontains $installDir) { $env:Path += ";$installDir" }
  Write-Host "Installed: $(Join-Path $installDir 'skilldo.exe')"
  if ($officialDefault) {
    Write-Host "Optional: run 'skilldo self-update --claim' to enable signed self-update when this version has an official signed release. If unavailable, keep using the original installation channel."
  }
} finally {
  try {
    $resolvedTemp = (Resolve-Path -LiteralPath $tempDir).ProviderPath
    $resolvedParent = [IO.Path]::GetDirectoryName($resolvedTemp)
    if (
      $resolvedParent.TrimEnd('\', '/') -eq $tempRoot.TrimEnd('\', '/') -and
      [IO.Path]::GetFileName($resolvedTemp) -eq $tempName -and
      (Test-NormalDirectoryChain -Directory $resolvedTemp)
    ) {
      Remove-Item -LiteralPath $resolvedTemp -Recurse -Force -ErrorAction Stop
    } else {
      Write-Warning "Skipped cleanup of an unexpected temporary directory."
    }
  } catch {
    Write-Warning "Could not safely clean up the temporary download directory: $($_.Exception.Message)"
  }
}
