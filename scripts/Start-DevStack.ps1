#Requires -Version 7.6

[CmdletBinding()]
param(
    [switch] $IngestNow,
    [switch] $RefreshNow
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$repositoryRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$configPath = Join-Path $repositoryRoot '.aprz-devstack.json'
$backendPackage = 'cargo-aprz-backend'
$processes = [Collections.Generic.List[Diagnostics.Process]]::new()

function New-DefaultConfig {
    @{
        schemaVersion = 1
        mode = 'minimal'
        filterCrates = @('tokio', 'arty', 'serde')
        apiListen = '127.0.0.1:8080'
        blobPort = 10000
        queuePort = 10001
        tablePort = 10002
        ingestHour = 2
        ingestMinute = 0
        refreshHour = 3
        refreshMinute = 0
        storageAccount = 'devstoreaccount1'
        storageContainer = 'aprz'
        storageKey = 'Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw=='
    }
}

function Write-DefaultConfig {
    $config = New-DefaultConfig
    $config | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $configPath -Encoding utf8
}

function Read-DevConfig {
    if (-not (Test-Path -LiteralPath $configPath)) {
        Write-DefaultConfig
    }

    try {
        $config = Get-Content -LiteralPath $configPath -Raw | ConvertFrom-Json -ErrorAction Stop
        if ($config.schemaVersion -ne 1) {
            throw "schemaVersion must be 1"
        }
        if ($config.mode -ne 'minimal') {
            throw "only mode 'minimal' is supported by this local stack script"
        }
        if (-not ($config.filterCrates -is [Array])) {
            throw 'filterCrates must be an array'
        }
        foreach ($name in @('apiListen', 'storageAccount', 'storageContainer', 'storageKey')) {
            if ([string]::IsNullOrWhiteSpace([string]$config.$name)) {
                throw "$name must be nonempty"
            }
        }
        foreach ($name in @('blobPort', 'queuePort', 'tablePort')) {
            $port = [int]$config.$name
            if ($port -lt 1 -or $port -gt 65535) {
                throw "$name must be a TCP port"
            }
        }
        foreach ($pair in @(
                @('ingestHour', 0, 23),
                @('ingestMinute', 0, 59),
                @('refreshHour', 0, 23),
                @('refreshMinute', 0, 59)
            )) {
            $value = [int]$config.($pair[0])
            if ($value -lt $pair[1] -or $value -gt $pair[2]) {
                throw "$($pair[0]) is outside its valid range"
            }
        }
        return $config
    }
    catch {
        throw "Cannot read '$configPath': $($_.Exception.Message). Delete the local config file and re-run Start-DevStack.ps1 to regenerate defaults."
    }
}

function Find-Azurite {
    $configured = Get-Command azurite -CommandType Application -ErrorAction SilentlyContinue
    if ($null -ne $configured) {
        return $configured.Source
    }

    $npx = Get-Command npx.cmd -CommandType Application -ErrorAction SilentlyContinue
    $npm = Get-Command npm.cmd -CommandType Application -ErrorAction SilentlyContinue
    if ($null -eq $npx -or $null -eq $npm) {
        throw 'Node.js, npm, and npx are required to install Azurite 3.35.0.'
    }
    & $npx.Source --yes 'azurite@3.35.0' --version | Out-Null
    $cache = (& $npm.Source config get cache).Trim()
    $packageFiles = Get-ChildItem -LiteralPath (Join-Path $cache '_npx') -Recurse -Filter package.json -ErrorAction Stop
    foreach ($packageFile in $packageFiles) {
        $package = Get-Content -LiteralPath $packageFile.FullName -Raw | ConvertFrom-Json
        if ($package.name -eq 'azurite' -and $package.version -eq '3.35.0') {
            $entry = Join-Path $packageFile.Directory.FullName 'dist\src\azurite.js'
            if (Test-Path -LiteralPath $entry) {
                return $entry
            }
        }
    }
    throw 'Azurite 3.35.0 was installed, but its entry point could not be found in the npm cache.'
}

function Start-ManagedProcess {
    param(
        [Parameter(Mandatory)] [string] $FilePath,
        [Parameter(Mandatory)] [string[]] $ArgumentList
    )
    $process = Start-Process -FilePath $FilePath -ArgumentList $ArgumentList -PassThru -NoNewWindow
    $processes.Add($process)
    return $process
}

function Wait-ForTcpPort {
    param(
        [Parameter(Mandatory)] [int] $Port,
        [TimeSpan] $Timeout = [TimeSpan]::FromMinutes(2)
    )
    $stopwatch = [Diagnostics.Stopwatch]::StartNew()
    while ($stopwatch.Elapsed -lt $Timeout) {
        $client = [Net.Sockets.TcpClient]::new()
        try {
            $client.Connect('127.0.0.1', $Port)
            return
        }
        catch {
            $script:ignored = $_
            Start-Sleep -Milliseconds 100
        }
        finally {
            $client.Dispose()
        }
    }
    throw "TCP port $Port did not become ready within $Timeout."
}

function StorageArguments {
    param([Parameter(Mandatory)] $Config)
    @(
        '--storage-account', $Config.storageAccount,
        '--storage-container', $Config.storageContainer,
        '--storage-blob-endpoint', "http://127.0.0.1:$($Config.blobPort)/$($Config.storageAccount)",
        '--storage-table-endpoint', "http://127.0.0.1:$($Config.tablePort)/$($Config.storageAccount)",
        '--storage-queue-endpoint', "http://127.0.0.1:$($Config.queuePort)/$($Config.storageAccount)",
        '--storage-key', $Config.storageKey
    )
}

function Invoke-BackendOnce {
    param(
        [Parameter(Mandatory)] [string] $Backend,
        [Parameter(Mandatory)] [string[]] $Role,
        [Parameter(Mandatory)] $Config
    )
    $arguments = @($Role) + (StorageArguments -Config $Config)
    & $Backend @arguments
}

function Stop-ManagedProcesses {
    foreach ($process in $processes.ToArray()) {
        if (-not $process.HasExited) {
            $process.CloseMainWindow() | Out-Null
            if (-not $process.WaitForExit(5000)) {
                Stop-Process -Id $process.Id -ErrorAction Stop
            }
        }
        $process.Dispose()
    }
    $processes.Clear()
}

try {
    $config = Read-DevConfig
    $cargo = Get-Command cargo -CommandType Application -ErrorAction Stop | Select-Object -First 1
    & $cargo.Source build --quiet --package $backendPackage

    $backend = Join-Path $repositoryRoot 'target\debug\cargo-aprz-backend.exe'
    if (-not (Test-Path -LiteralPath $backend)) {
        throw "Built backend executable was not found at '$backend'."
    }

    $azurite = Find-Azurite
    $azuriteFile = if ($azurite.EndsWith('.cmd') -or $azurite.EndsWith('.exe')) { $azurite } else {
        (Get-Command node.exe -CommandType Application -ErrorAction Stop).Source
    }
    [string[]] $azuriteArguments = if ($azuriteFile -ne $azurite) {
        @($azurite, '--inMemoryPersistence')
    }
    else {
        @('--inMemoryPersistence')
    }
    $azuriteArguments += @(
        '--skipApiVersionCheck',
        '--silent',
        '--loose',
        '--blobPort', [string]$config.blobPort,
        '--queuePort', [string]$config.queuePort,
        '--tablePort', [string]$config.tablePort
    )
    Start-ManagedProcess -FilePath $azuriteFile -ArgumentList $azuriteArguments | Out-Null
    Wait-ForTcpPort -Port $config.blobPort
    Wait-ForTcpPort -Port $config.queuePort
    Wait-ForTcpPort -Port $config.tablePort

    $ingestArguments = @('run-ingest') + (StorageArguments -Config $config)
    foreach ($prefix in @($config.filterCrates)) {
        $ingestArguments += @('--filter-crates', [string]$prefix)
    }
    if ($IngestNow) {
        Write-Output 'Immediate catalog ingest requested.'
    }
    & $backend @ingestArguments

    $apiArguments = @('serve-api', '--listen', $config.apiListen) + (StorageArguments -Config $config)
    Start-ManagedProcess -FilePath $backend -ArgumentList $apiArguments | Out-Null
    $apiPort = ([Uri]"http://$($config.apiListen)").Port
    Wait-ForTcpPort -Port $apiPort
    Start-ManagedProcess -FilePath $backend -ArgumentList (@('run-worker') + (StorageArguments -Config $config)) | Out-Null

    if ($RefreshNow) {
        Invoke-BackendOnce -Backend $backend -Role @('run-refresh-sweep') -Config $config
    }

    Write-Output "Fact Service: http://$($config.apiListen)"
    Write-Output 'Press Ctrl+C to stop the local development stack.'
    $ingestTime = [TimeSpan]::new([int]$config.ingestHour, [int]$config.ingestMinute, 0)
    $refreshTime = [TimeSpan]::new([int]$config.refreshHour, [int]$config.refreshMinute, 0)
    $now = [DateTime]::Now
    $today = [DateOnly]::FromDateTime($now)
    $lastIngestDate = $today
    $lastRefreshDate = if ($RefreshNow -or $now.TimeOfDay -ge $refreshTime) {
        $today
    }
    else {
        $today.AddDays(-1)
    }
    while ($true) {
        $now = [DateTime]::Now
        $today = [DateOnly]::FromDateTime($now)
        if ($now.TimeOfDay -ge $ingestTime -and $today -ne $lastIngestDate) {
            & $backend @ingestArguments
            $lastIngestDate = $today
        }
        if ($now.TimeOfDay -ge $refreshTime -and $today -ne $lastRefreshDate) {
            Invoke-BackendOnce -Backend $backend -Role @('run-refresh-sweep') -Config $config
            $lastRefreshDate = $today
        }
        foreach ($process in $processes.ToArray()) {
            if ($process.HasExited) {
                throw "$($process.ProcessName) exited unexpectedly with code $($process.ExitCode)."
            }
        }
        Start-Sleep -Seconds 10
    }
}
finally {
    Stop-ManagedProcesses
}
