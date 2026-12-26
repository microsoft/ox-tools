# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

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
$tunnelProcess = $null
$collectorContainerName = $null
$collectorDockerPath = $null
$collectorConfigPath = $null

function New-DefaultConfig {
    @{
        schemaVersion = 1
        mode = 'minimal'
        fullStack = $false
        stackName = ''
        subscription = ''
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
        resourceGroup = ''
        tunnelId = ''
        directTunnelUrl = ''
        frontDoorUrl = ''
        otlpLogsEndpoint = ''
        workspaceLogsPortalUrl = ''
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
        $hasStackName = $config.PSObject.Properties.Name -contains 'stackName' -and
            -not [string]::IsNullOrWhiteSpace([string]$config.stackName)
        $hasFullStackFlag = $config.PSObject.Properties.Name -contains 'fullStack' -and
            [bool]$config.fullStack
        $fullStack = $config.mode -eq 'full' -or $hasStackName -or $hasFullStackFlag
        if (-not $fullStack -and $config.mode -ne 'minimal') {
            throw "mode must be 'minimal' or 'full'"
        }
        if ($fullStack) {
            $config.mode = 'full'
        }
        if (-not ($config.filterCrates -is [Array])) {
            throw 'filterCrates must be an array'
        }
        foreach ($name in @('apiListen', 'storageAccount', 'storageContainer')) {
            if ([string]::IsNullOrWhiteSpace([string]$config.$name)) {
                throw "$name must be nonempty"
            }
        }
        if ($fullStack) {
            foreach ($name in @('stackName', 'tunnelId', 'directTunnelUrl')) {
                if ([string]::IsNullOrWhiteSpace([string]$config.$name)) {
                    throw "$name must be nonempty in full-stack mode"
                }
            }
        }
        else {
            if ([string]::IsNullOrWhiteSpace([string]$config.storageKey)) {
                throw 'storageKey must be nonempty in minimal mode'
            }
            foreach ($name in @('blobPort', 'queuePort', 'tablePort')) {
                $port = [int]$config.$name
                if ($port -lt 1 -or $port -gt 65535) {
                    throw "$name must be a TCP port"
                }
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
    $configured = Get-Command azurite -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($null -ne $configured) {
        return $configured.Source
    }

    $npx = Get-Command npx.cmd -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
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

function Start-DevTunnelHost {
    param(
        [Parameter(Mandatory)] [string] $DevTunnel,
        [Parameter(Mandatory)] [string] $TunnelId
    )
    return Start-Process -FilePath $DevTunnel -ArgumentList @('host', $TunnelId) -PassThru -NoNewWindow
}

function Start-OtelCollector {
    param(
        [Parameter(Mandatory)] [string] $LogsEndpoint
    )

    $localCollector = Get-Command otelcol-contrib -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    $docker = Get-Command docker -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    $useContainer = $null -eq $localCollector
    if ($useContainer -and $null -eq $docker) {
        throw "Full-stack OTel export requires either 'otelcol-contrib' on PATH or Docker."
    }

    $receiverEndpoint = if ($useContainer) { '0.0.0.0:4318' } else { '127.0.0.1:4318' }
    if ($useContainer) {
        $az = Get-Command az -CommandType Application -ErrorAction Stop | Select-Object -First 1
        $monitorToken = ([string](& $az.Source account get-access-token `
            --resource https://monitor.azure.com `
            --query accessToken `
            --output tsv)).Trim()
        if ([string]::IsNullOrWhiteSpace($monitorToken)) {
            throw 'Azure CLI did not return a token for https://monitor.azure.com.'
        }
        $collectorExtensions = ''
        $exporterAuthentication = @'
    headers:
      Authorization: "Bearer ${env:APRZ_MONITOR_TOKEN}"
'@
        $serviceExtensions = ''
        Write-Output 'Docker OTel collector fallback uses a host-minted Azure Monitor bearer token that expires in about one hour; restart the dev stack to mint a new token.'
    }
    else {
        $collectorExtensions = @'
extensions:
  azure_auth:
    use_default: true
    scopes:
      - https://monitor.azure.com/.default

'@
        $exporterAuthentication = @'
    auth:
      authenticator: azure_auth
'@
        $serviceExtensions = @'
  extensions:
    - azure_auth
'@
    }

    $collectorConfig = @"
$collectorExtensions
receivers:
  otlp:
    protocols:
      http:
        endpoint: $receiverEndpoint

processors:
  batch: {}

exporters:
  otlp_http/azuremonitor:
    logs_endpoint: `${env:APRZ_OTLP_LOGS_ENDPOINT}
$exporterAuthentication

service:
$serviceExtensions
  pipelines:
    logs:
      receivers:
        - otlp
      processors:
        - batch
      exporters:
        - otlp_http/azuremonitor
"@
    $script:collectorConfigPath = Join-Path (
        [System.IO.Path]::GetTempPath()
    ) "aprz-otel-$([Guid]::NewGuid()).yaml"
    $collectorConfig | Set-Content -LiteralPath $collectorConfigPath -Encoding utf8

    if ($useContainer) {
        $script:collectorDockerPath = $docker.Source
        $script:collectorContainerName = "aprz-otel-$([Guid]::NewGuid().ToString('N'))"
        $arguments = @(
            'run',
            '--rm',
            '--name', $collectorContainerName,
            '--publish', '127.0.0.1:4318:4318',
            '--mount', "type=bind,source=$collectorConfigPath,target=/etc/otelcol/config.yaml,readonly",
            '--env', "APRZ_OTLP_LOGS_ENDPOINT=$LogsEndpoint",
            '--env', "APRZ_MONITOR_TOKEN=$monitorToken"
        )
        $arguments += @(
            'otel/opentelemetry-collector-contrib:0.148.0',
            '--config=/etc/otelcol/config.yaml'
        )
        Start-ManagedProcess -FilePath $collectorDockerPath -ArgumentList $arguments | Out-Null
    }
    else {
        Start-ManagedProcess `
            -FilePath $localCollector.Source `
            -ArgumentList @("--config=$collectorConfigPath") | Out-Null
    }
    Wait-ForTcpPort -Port 4318
}

function Test-HttpHealth {
    param(
        [Parameter(Mandatory)] [string] $Url,
        [TimeSpan] $Timeout = [TimeSpan]::FromSeconds(5)
    )
    try {
        $response = Invoke-WebRequest -Uri $Url -TimeoutSec $Timeout.TotalSeconds -SkipHttpErrorCheck
        return $response.StatusCode -ge 200 -and $response.StatusCode -lt 300
    }
    catch {
        return $false
    }
}

function Wait-ForHttpHealth {
    param(
        [Parameter(Mandatory)] [string] $Url,
        [Parameter(Mandatory)] [Diagnostics.Process] $Process,
        [TimeSpan] $Timeout = [TimeSpan]::FromSeconds(60)
    )
    $stopwatch = [Diagnostics.Stopwatch]::StartNew()
    while ($stopwatch.Elapsed -lt $Timeout) {
        if ($Process.HasExited) {
            throw "The tunnel host exited before '$Url' became healthy (exit code $($Process.ExitCode))."
        }
        if (Test-HttpHealth -Url $Url) {
            return
        }
        Start-Sleep -Milliseconds 500
    }
    throw "HTTP endpoint '$Url' did not become healthy within $Timeout."
}

function Test-CatalogManifestExists {
    param([Parameter(Mandatory)] $Config)
    if ($Config.mode -eq 'minimal') {
        $manifestUrl = "http://127.0.0.1:$($Config.blobPort)/$($Config.storageAccount)/$($Config.storageContainer)/catalog/catalog-manifest.json"
        try {
            $response = Invoke-WebRequest -Uri $manifestUrl -Method Head -TimeoutSec 5 -SkipHttpErrorCheck
            return $response.StatusCode -eq 200
        }
        catch {
            return $false
        }
    }

    $az = Get-Command az -CommandType Application -ErrorAction Stop | Select-Object -First 1
    $exists = ([string](& $az.Source storage blob exists `
        --account-name $Config.storageAccount `
        --container-name $Config.storageContainer `
        --name 'catalog/catalog-manifest.json' `
        --auth-mode login `
        --query exists `
        --output tsv)).Trim()
    return $exists -ieq 'true'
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
    [string[]] $arguments = @(
        '--storage-account', $Config.storageAccount,
        '--storage-container', $Config.storageContainer
    )
    if ($Config.mode -eq 'minimal') {
        $arguments += @(
            '--storage-blob-endpoint', "http://127.0.0.1:$($Config.blobPort)/$($Config.storageAccount)",
            '--storage-table-endpoint', "http://127.0.0.1:$($Config.tablePort)/$($Config.storageAccount)",
            '--storage-queue-endpoint', "http://127.0.0.1:$($Config.queuePort)/$($Config.storageAccount)",
            '--storage-key', $Config.storageKey
        )
    }
    return $arguments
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
    if ($null -ne $tunnelProcess) {
        if (-not $tunnelProcess.HasExited) {
            $tunnelProcess.CloseMainWindow() | Out-Null
            if (-not $tunnelProcess.WaitForExit(5000)) {
                Stop-Process -Id $tunnelProcess.Id -ErrorAction Stop
            }
        }
        $tunnelProcess.Dispose()
        $script:tunnelProcess = $null
    }

    if (-not [string]::IsNullOrWhiteSpace($collectorContainerName) -and
        -not [string]::IsNullOrWhiteSpace($collectorDockerPath)
    ) {
        try {
            & $collectorDockerPath stop --time 10 $collectorContainerName 2>$null
        }
        catch {
            Write-Verbose "OTel collector container cleanup failed: $($_.Exception.Message)"
        }
        $script:collectorContainerName = $null
        $script:collectorDockerPath = $null
    }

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
    if (-not [string]::IsNullOrWhiteSpace($collectorConfigPath)) {
        Remove-Item -LiteralPath $collectorConfigPath -Force -ErrorAction SilentlyContinue
        $script:collectorConfigPath = $null
    }
}

try {
    $config = Read-DevConfig
    $cargo = Get-Command cargo -CommandType Application -ErrorAction Stop | Select-Object -First 1
    & $cargo.Source build --quiet --package $backendPackage

    $backend = Join-Path $repositoryRoot 'target\debug\cargo-aprz-backend.exe'
    if (-not (Test-Path -LiteralPath $backend)) {
        throw "Built backend executable was not found at '$backend'."
    }

    if ($config.mode -eq 'minimal') {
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
    }
    $hasOtlpLogsEndpoint = $config.PSObject.Properties.Name -contains 'otlpLogsEndpoint' -and
        -not [string]::IsNullOrWhiteSpace([string]$config.otlpLogsEndpoint)
    if ($config.mode -eq 'full' -and $hasOtlpLogsEndpoint) {
        $env:APRZ_OTLP_LOGS_ENDPOINT = [string]$config.otlpLogsEndpoint
        $env:OTEL_EXPORTER_OTLP_LOGS_ENDPOINT = 'http://127.0.0.1:4318/v1/logs'
        $env:APRZ_ENVIRONMENT = [string]$config.stackName
        Start-OtelCollector -LogsEndpoint ([string]$config.otlpLogsEndpoint)
    }

    $ingestArguments = @('run-ingest') + (StorageArguments -Config $config)
    foreach ($prefix in @($config.filterCrates)) {
        $ingestArguments += @('--filter-crates', [string]$prefix)
    }
    $ranStartupIngest = $false
    if ($IngestNow -or -not (Test-CatalogManifestExists -Config $config)) {
        if ($IngestNow) {
            Write-Output 'Immediate catalog ingest requested.'
        }
        else {
            Write-Output 'Catalog manifest was not found; running the initial ingest.'
        }
        & $backend @ingestArguments
        $ranStartupIngest = $true
    }
    else {
        Write-Output 'Catalog manifest already exists; skipping the initial ingest.'
    }

    $apiArguments = @('serve-api', '--listen', $config.apiListen) + (StorageArguments -Config $config)
    Start-ManagedProcess -FilePath $backend -ArgumentList $apiArguments | Out-Null
    $apiPort = ([Uri]"http://$($config.apiListen)").Port
    Wait-ForTcpPort -Port $apiPort
    Start-ManagedProcess -FilePath $backend -ArgumentList (@('run-worker') + (StorageArguments -Config $config)) | Out-Null

    if ($config.mode -eq 'full') {
        $devTunnel = Get-Command devtunnel -CommandType Application -ErrorAction Stop |
            Select-Object -First 1
        $tunnelUser = & $devTunnel.Source user show --json | ConvertFrom-Json -ErrorAction Stop
        if ($tunnelUser.PSObject.Properties.Name -contains 'status' -and
            [string]$tunnelUser.status -ieq 'Not logged in'
        ) {
            throw "Microsoft Dev Tunnels is not logged in. Run 'devtunnel user login' interactively, then rerun Start-DevStack.ps1."
        }
        $tunnelProcess = Start-DevTunnelHost `
            -DevTunnel $devTunnel.Source `
            -TunnelId ([string]$config.tunnelId)
        Wait-ForHttpHealth `
            -Url "$($config.directTunnelUrl.TrimEnd('/'))/healthz" `
            -Process $tunnelProcess `
            -Timeout ([TimeSpan]::FromSeconds(60))
    }

    if ($RefreshNow) {
        Invoke-BackendOnce -Backend $backend -Role @('run-refresh-sweep') -Config $config
    }

    Write-Output "Local URL: http://$($config.apiListen)"
    if ($config.mode -eq 'full') {
        Write-Output "Direct Dev Tunnel URL: $($config.directTunnelUrl)"
        if (-not [string]::IsNullOrWhiteSpace([string]$config.frontDoorUrl)) {
            Write-Output "Azure Front Door URL: $($config.frontDoorUrl)"
        }
    }
    Write-Output 'Press Ctrl+C to stop the local development stack.'
    $ingestTime = [TimeSpan]::new([int]$config.ingestHour, [int]$config.ingestMinute, 0)
    $refreshTime = [TimeSpan]::new([int]$config.refreshHour, [int]$config.refreshMinute, 0)
    $now = [DateTime]::Now
    $today = [DateOnly]::FromDateTime($now)
    $lastIngestDate = if ($ranStartupIngest -or $now.TimeOfDay -ge $ingestTime) {
        $today
    }
    else {
        $today.AddDays(-1)
    }
    $lastRefreshDate = if ($RefreshNow -or $now.TimeOfDay -ge $refreshTime) {
        $today
    }
    else {
        $today.AddDays(-1)
    }
    $directTunnelHealthUrl = if ($config.mode -eq 'full') {
        "$($config.directTunnelUrl.TrimEnd('/'))/healthz"
    }
    else {
        $null
    }
    $apiHealthUrl = "http://$($config.apiListen)/healthz"
    # These bounded delays avoid a crash loop while still recovering quickly from transient outages.
    [int[]] $tunnelBackoffSeconds = @(2, 5, 10, 30)
    $tunnelBackoffIndex = 0
    $tunnelStartedAt = [DateTime]::UtcNow
    $lastTunnelHealthProbe = [DateTime]::UtcNow
    $tunnelHealthFailureCount = 0
    $previousLoopTime = [DateTime]::UtcNow

    while ($true) {
        $loopTime = [DateTime]::UtcNow
        $loopDeltaSeconds = ($loopTime - $previousLoopTime).TotalSeconds
        $previousLoopTime = $loopTime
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

        if ($config.mode -eq 'full') {
            $restartTunnel = $false
            if ($tunnelProcess.HasExited) {
                Write-Warning "Dev Tunnel host exited unexpectedly with code $($tunnelProcess.ExitCode); restarting it."
                $restartTunnel = $true
            }
            elseif ($loopDeltaSeconds -gt 45 -and -not (Test-HttpHealth -Url $directTunnelHealthUrl)) {
                Write-Warning 'System sleep or resume appears to have interrupted the Dev Tunnel; restarting it.'
                $restartTunnel = $true
            }

            if ($restartTunnel) {
                if (-not $tunnelProcess.HasExited) {
                    Stop-Process -Id $tunnelProcess.Id -ErrorAction Stop
                    $tunnelProcess.WaitForExit(5000) | Out-Null
                }
                $tunnelProcess.Dispose()
                $tunnelProcess = $null
                $delay = $tunnelBackoffSeconds[[Math]::Min($tunnelBackoffIndex, $tunnelBackoffSeconds.Count - 1)]
                $tunnelBackoffIndex = [Math]::Min($tunnelBackoffIndex + 1, $tunnelBackoffSeconds.Count - 1)
                Start-Sleep -Seconds $delay
                $tunnelProcess = Start-DevTunnelHost `
                    -DevTunnel $devTunnel.Source `
                    -TunnelId ([string]$config.tunnelId)
                $tunnelStartedAt = [DateTime]::UtcNow
                $lastTunnelHealthProbe = $tunnelStartedAt
                $tunnelHealthFailureCount = 0
                $script:tunnelProcess = $tunnelProcess
            }
            elseif (($loopTime - $lastTunnelHealthProbe).TotalSeconds -ge 60) {
                $lastTunnelHealthProbe = $loopTime
                if (Test-HttpHealth -Url $apiHealthUrl) {
                    if (Test-HttpHealth -Url $directTunnelHealthUrl) {
                        $tunnelHealthFailureCount = 0
                        if (($loopTime - $tunnelStartedAt).TotalSeconds -ge 60) {
                            $tunnelBackoffIndex = 0
                        }
                    }
                    else {
                        $tunnelHealthFailureCount++
                        if ($tunnelHealthFailureCount -ge 3) {
                            Write-Warning 'Dev Tunnel health checks failed repeatedly while the local API remained healthy; restarting it.'
                            Stop-Process -Id $tunnelProcess.Id -ErrorAction Stop
                            $tunnelProcess.WaitForExit(5000) | Out-Null
                            $tunnelProcess.Dispose()
                            $tunnelProcess = $null
                            $delay = $tunnelBackoffSeconds[[Math]::Min($tunnelBackoffIndex, $tunnelBackoffSeconds.Count - 1)]
                            $tunnelBackoffIndex = [Math]::Min($tunnelBackoffIndex + 1, $tunnelBackoffSeconds.Count - 1)
                            Start-Sleep -Seconds $delay
                            $tunnelProcess = Start-DevTunnelHost `
                                -DevTunnel $devTunnel.Source `
                                -TunnelId ([string]$config.tunnelId)
                            $tunnelStartedAt = [DateTime]::UtcNow
                            $tunnelHealthFailureCount = 0
                        }
                    }
                }
            }
        }
        Start-Sleep -Seconds 10
    }
}
finally {
    Stop-ManagedProcesses
}
