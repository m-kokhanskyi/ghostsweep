# Installs the latest ghostsweep release for Windows, without Rust and without
# administrator rights, adds its folder to the user's PATH and starts it: every
# 15 minutes it cleans up what dead sessions left. An update keeps the config,
# also a mode turned off with `disable`.
#   $env:GHOSTSWEEP_INSTALL_DIR  where to put it (default: %LOCALAPPDATA%\Programs\ghostsweep)
#   $env:GHOSTSWEEP_VERSION      a tag such as v0.1.0 (default: the latest release)
#   $env:GHOSTSWEEP_NO_TIMER     1: only put the program there; `ghostsweep install` starts it
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue' # it slows downloads down in Windows PowerShell
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'https://github.com/m-kokhanskyi/ghostsweep'
    $dir = if ($env:GHOSTSWEEP_INSTALL_DIR) { $env:GHOSTSWEEP_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\ghostsweep' }
    $from = if ($env:GHOSTSWEEP_VERSION) { "$repo/releases/download/$env:GHOSTSWEEP_VERSION" } else { "$repo/releases/latest/download" }
    if ($env:GHOSTSWEEP_DOWNLOAD_URL) { $from = $env:GHOSTSWEEP_DOWNLOAD_URL } # for tests
    # From the registry: an emulated PowerShell on ARM calls the computer AMD64.
    $machine = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment').PROCESSOR_ARCHITECTURE
    $arch = if ($machine -eq 'ARM64') { 'aarch64' } else { 'x86_64' }
    $archive = "ghostsweep-$arch-pc-windows-msvc.zip"

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('ghostsweep-' + [Guid]::NewGuid())
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        Write-Host "Downloading $archive"
        Invoke-WebRequest -UseBasicParsing "$from/$archive" -OutFile "$tmp\$archive"
        Invoke-WebRequest -UseBasicParsing "$from/SHA256SUMS" -OutFile "$tmp\SHA256SUMS"
        $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { ($_ -split '\s+\*?')[1] -eq $archive }
        $got = (Get-FileHash "$tmp\$archive" -Algorithm SHA256).Hash
        if (-not $line -or ($line -split '\s+')[0] -ne $got) { throw "The checksum of $archive is wrong; nothing was installed." }

        Expand-Archive "$tmp\$archive" $tmp
        $version = & "$tmp\ghostsweep\ghostsweep.exe" --version
        if ($LASTEXITCODE -ne 0) { throw "The downloaded program does not start on this computer (exit code $LASTEXITCODE); nothing was installed." }
        New-Item -ItemType Directory -Force $dir | Out-Null
        Copy-Item -Force "$tmp\ghostsweep\ghostsweep.exe" (Join-Path $dir 'ghostsweep.exe')
    }
    finally {
        # Windows holds a program for a moment after it ran.
        for ($i = 0; $i -lt 20 -and (Test-Path -LiteralPath $tmp); $i++) {
            if ($i) { Start-Sleep -Milliseconds 250 }
            Remove-Item -Recurse -Force -LiteralPath $tmp -ErrorAction SilentlyContinue
        }
    }

    $path = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($path -split ';') -notcontains $dir) {
        [Environment]::SetEnvironmentVariable('Path', ((@($path -split ';' | Where-Object { $_ }) + $dir) -join ';'), 'User')
    }
    if (($env:Path -split ';') -notcontains $dir) { $env:Path += ";$dir" }
    Write-Host "Installed $version in $dir"
    if (-not $env:GHOSTSWEEP_NO_TIMER) {
        & (Join-Path $dir 'ghostsweep.exe') install
        if ($LASTEXITCODE -ne 0) { throw "The program is installed, but it could not be started. Try again: ghostsweep install" }
        Write-Host "'ghostsweep status' shows what the next pass cleans, 'ghostsweep uninstall' stops it."
    }
}
