# DownVid CLI installer for Windows (PowerShell 5.1 or newer).
#
#   irm https://raw.githubusercontent.com/reinanbr/downvid_cli/main/install.ps1 | iex
#
# Downloads the latest release, checks its SHA-256 against the release's
# SHA256SUMS.txt, installs downvid.exe in %LOCALAPPDATA%\Programs\downvid and
# adds that folder to the user's PATH. Environment variables:
#   DOWNVID_INSTALL_DIR  install folder
#   DOWNVID_VERSION      a release tag such as v0.1.0 (default: the latest)
#   DOWNVID_DOWNLOAD_URL folder with the release files (mirrors, tests)

# Everything runs in its own scope, so `irm | iex` leaves the session's
# variables and preferences untouched.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue' # Invoke-WebRequest is much faster without it
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $Repo = 'reinanbr/downvid_cli'
    $Dir = if ($env:DOWNVID_INSTALL_DIR) { $env:DOWNVID_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\downvid' }
    $Version = if ($env:DOWNVID_VERSION) { $env:DOWNVID_VERSION } else { 'latest' }

    # The x86_64 build also runs on Windows on ARM (x64 emulation).
    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($env:PROCESSOR_ARCHITEW6432) { $arch = $env:PROCESSOR_ARCHITEW6432 }
    if ($arch -notin @('AMD64', 'ARM64')) {
        throw "downvid installer: no prebuilt binary for $arch (64-bit Windows is required)"
    }

    $base = if ($env:DOWNVID_DOWNLOAD_URL) {
        $env:DOWNVID_DOWNLOAD_URL.TrimEnd('/')
    } elseif ($Version -eq 'latest') {
        "https://github.com/$Repo/releases/latest/download"
    } else {
        "https://github.com/$Repo/releases/download/$Version"
    }
    $asset = 'downvid-windows-x86_64.zip'
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("downvid-" + [Guid]::NewGuid())
    New-Item -ItemType Directory -Path $tmp | Out-Null

    try {
        Write-Host "Downloading $asset ($Version)..."
        $zip = Join-Path $tmp $asset
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $zip

        # PowerShell 5.1 and 7 throw different exception types for HTTP
        # errors, so a failed SHA256SUMS.txt download is caught on its own.
        $sums = $null
        try {
            $sums = (Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS.txt").Content
            if ($sums -is [byte[]]) { $sums = [Text.Encoding]::UTF8.GetString($sums) }
        } catch {
            Write-Host 'No SHA256SUMS.txt found; skipping the checksum.'
        }
        if ($sums) {
            $line = ($sums -split "`n") | Where-Object { $_ -match "\s\*?$([regex]::Escape($asset))\s*$" } | Select-Object -First 1
            if ($line) {
                $want = ($line -split '\s+')[0].ToLower()
                $got = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash.ToLower()
                if ($want -ne $got) { throw "downvid installer: checksum mismatch for $asset" }
                Write-Host 'Checksum OK.'
            }
        }

        Expand-Archive -Path $zip -DestinationPath $tmp -Force
        New-Item -ItemType Directory -Force -Path $Dir | Out-Null
        Copy-Item -Force (Join-Path $tmp 'downvid-windows-x86_64\downvid.exe') (Join-Path $Dir 'downvid.exe')
    } finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }

    $exe = Join-Path $Dir 'downvid.exe'
    Write-Host "Installed: $(& $exe --version) -> $exe"

    # Add the folder to the user's PATH (no admin rights needed).
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @($userPath -split ';' | Where-Object { $_ })
    if ($parts -notcontains $Dir) {
        [Environment]::SetEnvironmentVariable('Path', (($parts + $Dir) -join ';'), 'User')
        $env:Path = "$env:Path;$Dir"
        Write-Host "Added $Dir to your PATH (new terminals will find downvid)."
    }
    Write-Host 'Try it: downvid https://music.youtube.com/watch?v=dyVCd0MkCcw'
}
