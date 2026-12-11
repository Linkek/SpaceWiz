[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Version,
    [Parameter(Mandatory)] [string] $PackageDir,
    [Parameter(Mandatory)] [string] $OutputDir,
    [Parameter(Mandatory)] [string] $Compiler
)

$ErrorActionPreference = 'Stop'
$package = (Resolve-Path -LiteralPath $PackageDir).Path
$output = New-Item -ItemType Directory -Force -Path $OutputDir

& $Compiler "/DVersion=$Version" "/DPackageDir=$package" "/DOutputDir=$($output.FullName)" (Join-Path $PSScriptRoot 'setup.iss')
if ($LASTEXITCODE -ne 0) { throw "Inno Setup exited with status $LASTEXITCODE." }
