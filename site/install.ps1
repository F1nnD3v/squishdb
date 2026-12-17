# Install or upgrade the SquishDB CLI on Windows from GitHub Releases with SHA-256 verification.
# Usage:
#   irm https://f1nnd3v.github.io/squishdb/install.ps1 | iex
#   $env:SQUISHDB_VERSION = "v0.5.0-alpha.2"; irm https://f1nnd3v.github.io/squishdb/install.ps1 | iex
$ErrorActionPreference = "Stop"

$Repo = "F1nnD3v/squishdb"
$Target = "x86_64-pc-windows-msvc"
$InstallDir = if ($env:SQUISHDB_INSTALL_DIR) {
  $env:SQUISHDB_INSTALL_DIR
} else {
  Join-Path $env:LOCALAPPDATA "Programs\squishdb\bin"
}

$Version = $env:SQUISHDB_VERSION
if (-not $Version) {
  $Headers = @{
    "Accept"     = "application/vnd.github+json"
    "User-Agent" = "squishdb-installer"
  }
  $Releases = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases" -Headers $Headers
  $Published = $Releases | Where-Object { -not $_.draft } | Select-Object -First 1
  if (-not $Published) {
    throw "Could not determine the latest SquishDB release tag."
  }
  $Version = $Published.tag_name
}

$Archive = "squishdb-$Version-$Target.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Version"
$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("squishdb-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
  $ZipPath = Join-Path $TmpDir $Archive
  $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"

  Write-Host "Downloading SquishDB $Version ($Target)..."
  Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Archive" -OutFile $ZipPath
  Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath

  $Expected = $null
  foreach ($Line in Get-Content $SumsPath) {
    if ($Line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$' -and $Matches[2].Trim() -eq $Archive) {
      $Expected = $Matches[1].ToLowerInvariant()
      break
    }
  }
  if (-not $Expected) {
    throw "Checksum for $Archive not found in SHA256SUMS.txt."
  }

  $Actual = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLowerInvariant()
  if ($Actual -ne $Expected) {
    throw "SHA-256 mismatch for $Archive (expected $Expected, got $Actual)."
  }

  Expand-Archive -Path $ZipPath -DestinationPath $TmpDir -Force
  $StageBin = Join-Path $TmpDir "squishdb-$Version-$Target\squishdb.exe"
  if (-not (Test-Path $StageBin)) {
    throw "Expected binary not found at $StageBin."
  }

  New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
  $DestBin = Join-Path $InstallDir "squishdb.exe"
  Copy-Item -Path $StageBin -Destination $DestBin -Force

  if (-not $env:SQUISHDB_NO_MODIFY_PATH) {
    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathEntries = if ($UserPath) { $UserPath.Split(";") | Where-Object { $_ } } else { @() }
    if ($PathEntries -notcontains $InstallDir) {
      $NewPath = ($PathEntries + $InstallDir) -join ";"
      [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
      Write-Host "Added $InstallDir to your user PATH. Open a new terminal to run 'squishdb'."
    }
  }

  Write-Host "Installed SquishDB $Version to $DestBin"
  Write-Host "Re-run this installer command anytime to upgrade to the latest release."
} finally {
  Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
}
