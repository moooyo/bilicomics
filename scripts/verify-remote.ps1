param(
    [string]$RemoteRoot = '',
    [string]$RemoteTargetDirectory = '',
    [ValidateSet('core', 'defaults', 'pointer', 'reader', 'guest', 'startup', 'lifecycle', 'launcher', 'package')]
    [string[]]$Phases = @('core', 'defaults', 'pointer', 'reader', 'guest', 'startup', 'lifecycle', 'launcher'),
    [string]$EvidenceDirectory = '',
    [switch]$Kindle,
    [switch]$CheckOnly,
    [ValidateRange(1, 2147483647)]
    [int]$CargoBuildJobs = 12
)

$ErrorActionPreference = 'Stop'
if ($CheckOnly -and $Kindle) {
    throw 'CheckOnly cannot be combined with Kindle.'
}
$projectRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($RemoteRoot)) {
    $runIdentity = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssZ') + '-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
    $RemoteRoot = '/root/bilicomics-verification-' + $runIdentity
}
$runName = ($RemoteRoot.TrimEnd('/') -split '/')[-1]
if ([string]::IsNullOrWhiteSpace($EvidenceDirectory)) {
    $EvidenceDirectory = Join-Path $projectRoot ('artifacts\verification\remote-runs\' + $runName)
}
$EvidenceDirectory = [System.IO.Path]::GetFullPath($EvidenceDirectory)

$sharedScript = Join-Path $projectRoot 'third_party\kindle-dev-kit\tools\physical\verify_remote.ps1'
Push-Location $projectRoot
try {
    & $sharedScript `
        -AppName 'bilicomics' `
        -RemoteHost 'test-env' `
        -RemoteRoot $RemoteRoot `
        -RemoteTargetDirectory $RemoteTargetDirectory `
        -Phases $Phases `
        -EvidenceDirectory $EvidenceDirectory `
        -CheckScript 'scripts/check-remote.sh' `
        -Kindle:$Kindle `
        -CheckOnly:$CheckOnly `
        -CargoBuildJobs $CargoBuildJobs
} finally {
    Pop-Location
}

if ($Kindle) {
    $connectionOptions = @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', '-o', 'ServerAliveInterval=20', '-o', 'ServerAliveCountMax=3')
    & scp @connectionOptions "test-env:$RemoteRoot/app/artifacts/verification/bilicomics-kindle-*-dev.zip" $EvidenceDirectory
    if ($LASTEXITCODE -ne 0) { throw 'Development archive retrieval failed.' }
    & scp @connectionOptions "test-env:$RemoteRoot/app/artifacts/verification/bilicomics-kindle-*-dev.manifest.json" $EvidenceDirectory
    if ($LASTEXITCODE -ne 0) { throw 'Development manifest retrieval failed.' }
}
