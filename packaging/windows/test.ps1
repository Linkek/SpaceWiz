[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Version,
    [Parameter(Mandatory)] [string] $OutputDir,
    [switch] $PortableOnly
)

$ErrorActionPreference = 'Stop'
$output = (Resolve-Path -LiteralPath $OutputDir).Path
$installDir = Join-Path $env:LOCALAPPDATA 'Programs\SpaceWiz'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'SpaceWiz.lnk'
$uninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{0DFE5C9D-E1B1-4E17-AE1C-80C6D190FEB1}_is1'
$payload = @('spacewiz.exe', 'spacewiz-scan.exe', 'LICENSE', 'THIRD-PARTY-NOTICES.txt', 'COPYRIGHT-library.html')
$arguments = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
$scratch = [IO.Directory]::CreateTempSubdirectory('spacewiz-package-test-')
$fixture = Join-Path $scratch 'scan fixture'
$portable = Join-Path $scratch 'portable'
$uninstaller = Join-Path $installDir 'unins000.exe'

function Get-RawUserPath {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment')
    if ($null -eq $key) { return }
    try {
        $path = $key.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
        if ($null -ne $path) {
            [pscustomobject]@{ Value = $path; Kind = $key.GetValueKind('Path') }
        }
    } finally {
        $key.Dispose()
    }
}

function Assert-PackagedScanner([string] $Directory) {
    $scanner = Join-Path $Directory 'spacewiz-scan.exe'
    $reportedVersion = & $scanner --version
    if ($LASTEXITCODE -ne 0 -or $reportedVersion -ne "spacewiz-scan $Version") {
        throw "Unexpected scanner version from $Directory."
    }
    $result = & $scanner $fixture
    if ($LASTEXITCODE -ne 0 -or $result -notcontains 'files=1' -or
        $result -notcontains 'apparent_bytes=8' -or $result -notcontains 'errors=0') {
        throw "The packaged scanner did not count the fixture correctly: $result"
    }
}

try {
    New-Item -ItemType Directory -Path $fixture | Out-Null
    [IO.File]::WriteAllText((Join-Path $fixture 'sample.txt'), 'SpaceWiz')
    Expand-Archive -LiteralPath (Join-Path $output 'spacewiz-x86_64-pc-windows-msvc.zip') -DestinationPath $portable
    $hashes = @{}
    foreach ($name in $payload) {
        $hashes[$name] = (Get-FileHash -LiteralPath (Join-Path $portable $name) -Algorithm SHA256).Hash
    }
    Assert-PackagedScanner $portable
    if ($PortableOnly) { return }

    $originalPath = Get-RawUserPath
    if ((Test-Path -LiteralPath $installDir) -or (Test-Path -LiteralPath $shortcut) -or
        (Test-Path -LiteralPath "HKCU:\$uninstallKey") -or
        ($originalPath.Value -split ';') -contains $installDir) {
        throw 'Run this smoke test in a disposable Windows profile with no SpaceWiz installation.'
    }

    try {
        $setup = Join-Path $output 'spacewiz-windows-x64-setup.exe'
        $expectedUserPath = if ($originalPath.Value) { "$($originalPath.Value);$installDir" } else { $installDir }
        foreach ($attempt in 1, 2) {
            $process = Start-Process -FilePath $setup -ArgumentList $arguments -WindowStyle Hidden -Wait -PassThru
            if ($process.ExitCode -ne 0) { throw "Setup exited with status $($process.ExitCode)." }
            foreach ($name in $payload) {
                if ((Get-FileHash -LiteralPath (Join-Path $installDir $name) -Algorithm SHA256).Hash -ne $hashes[$name]) {
                    throw "The installed $name differs from the portable build."
                }
            }
            Assert-PackagedScanner $installDir
            if (-not (Test-Path -LiteralPath $shortcut -PathType Leaf)) { throw 'The Start menu shortcut is missing.' }
            $wsh = New-Object -ComObject 'WScript.Shell'
            if ($wsh.CreateShortcut($shortcut).TargetPath -ne (Join-Path $installDir 'spacewiz.exe')) {
                throw 'The Start menu shortcut does not launch the installed SpaceWiz.'
            }
            $path = Get-RawUserPath
            if ($path.Value -cne $expectedUserPath -or ($originalPath -and $path.Kind -ne $originalPath.Kind)) {
                throw 'Setup must add one SpaceWiz entry while preserving the original user PATH and its registry type.'
            }
            $registration = Get-ItemProperty -LiteralPath "HKCU:\$uninstallKey"
            if ($registration.DisplayVersion -ne $Version) { throw 'The current-user uninstall registration has the wrong version.' }
        }
        Write-Output 'Verified the portable build, per-user setup, reinstall, Start menu shortcut, and scanner.'
    } finally {
        if (Test-Path -LiteralPath $uninstaller -PathType Leaf) {
            $removed = Start-Process -FilePath $uninstaller -ArgumentList $arguments -WindowStyle Hidden -Wait -PassThru
            if ($removed.ExitCode -ne 0) { throw "Uninstaller exited with status $($removed.ExitCode)." }
            foreach ($name in $payload) {
                if (Test-Path -LiteralPath (Join-Path $installDir $name)) { throw "Uninstall left the installed $name." }
            }
            $path = Get-RawUserPath
            if ((Test-Path -LiteralPath $shortcut) -or (Test-Path -LiteralPath "HKCU:\$uninstallKey") -or
                $path.Value -cne $originalPath.Value -or $path.Kind -ne $originalPath.Kind) {
                throw 'Uninstall must remove its Start menu and uninstall registration and restore the original user PATH.'
            }
            Write-Output 'Verified uninstall removed the payload and startup menu shortcut and restored the user PATH.'
        }
    }
} finally {
    $scratch.Delete($true)
}
