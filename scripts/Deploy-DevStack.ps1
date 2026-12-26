# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

#Requires -Version 7.6

[CmdletBinding(
    SupportsShouldProcess,
    DefaultParameterSetName = 'Deploy'
)]
param(
    [Parameter(Mandatory)]
    [ValidatePattern('^[a-z0-9](?:[a-z0-9-]{0,30}[a-z0-9])?$')]
    [string] $StackName,

    [Parameter(Mandatory, ParameterSetName = 'Deploy')]
    [string] $Location,

    [Parameter(Mandatory, ParameterSetName = 'Deploy')]
    [Parameter(ParameterSetName = 'Destroy')]
    [string] $Subscription,

    [Parameter(ParameterSetName = 'Deploy')]
    [switch] $WithFrontDoor,

    [Parameter(ParameterSetName = 'Deploy')]
    [switch] $NoFrontDoor,

    [Parameter(Mandatory, ParameterSetName = 'Destroy')]
    [Alias('Unapply')]
    [switch] $Destroy,

    [Parameter(ParameterSetName = 'Destroy')]
    [switch] $Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$repositoryRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$configPath = Join-Path $repositoryRoot '.aprz-devstack.json'
$templatePath = Join-Path $repositoryRoot 'infra\bicep\devstack.bicep'
$resourceGroupName = "aprz-dev-$StackName"

function New-MinimalConfig {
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

function Write-DevConfig {
    param([Parameter(Mandatory)] [Collections.IDictionary] $Config)
    $Config | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $configPath -Encoding utf8
}

function Read-ExistingConfig {
    if (-not (Test-Path -LiteralPath $configPath)) {
        return New-MinimalConfig
    }

    $object = Get-Content -LiteralPath $configPath -Raw | ConvertFrom-Json -ErrorAction Stop
    $config = [Collections.Specialized.OrderedDictionary]::new()
    foreach ($property in $object.PSObject.Properties) {
        $config[$property.Name] = $property.Value
    }
    return $config
}

function Get-ConfigValue {
    param(
        [Parameter(Mandatory)] [Collections.IDictionary] $Config,
        [Parameter(Mandatory)] [string] $Name,
        [object] $Default = $null
    )
    return $Config.Contains($Name) ? $Config[$Name] : $Default
}

function Get-ApiPort {
    param([Parameter(Mandatory)] [Collections.IDictionary] $Config)
    $listen = [string](Get-ConfigValue -Config $Config -Name apiListen -Default '127.0.0.1:8080')
    return ([Uri]"http://$listen").Port
}

function Find-TunnelValue {
    param(
        [Parameter(Mandatory)] [object] $Value,
        [Parameter(Mandatory)] [string] $Name
    )
    if ($null -eq $Value) {
        return $null
    }
    if ($Value -is [Collections.IDictionary]) {
        foreach ($key in $Value.Keys) {
            if ([string]$key -ieq $Name) {
                return [string]$Value[$key]
            }
            if ($null -ne $Value[$key]) {
                $nested = Find-TunnelValue -Value $Value[$key] -Name $Name
                if ($null -ne $nested) {
                    return $nested
                }
            }
        }
        return $null
    }
    if ($Value -is [PSCustomObject]) {
        foreach ($property in $Value.PSObject.Properties) {
            if ($property.Name -ieq $Name) {
                return [string]$property.Value
            }
            if ($null -ne $property.Value) {
                $nested = Find-TunnelValue -Value $property.Value -Name $Name
                if ($null -ne $nested) {
                    return $nested
                }
            }
        }
        return $null
    }
    if ($Value -is [Array]) {
        foreach ($item in $Value) {
            if ($null -ne $item) {
                $nested = Find-TunnelValue -Value $item -Name $Name
                if ($null -ne $nested) {
                    return $nested
                }
            }
        }
    }
    return $null
}

function Find-TunnelUrl {
    param([Parameter(Mandatory)] [object] $Value)
    if ($null -eq $Value) {
        return $null
    }
    if ($Value -is [Collections.IDictionary]) {
        foreach ($item in $Value.Values) {
            if ($null -ne $item) {
                $url = Find-TunnelUrl -Value $item
                if ($null -ne $url) {
                    return $url
                }
            }
        }
    }
    elseif ($Value -is [PSCustomObject]) {
        foreach ($property in $Value.PSObject.Properties) {
            if ($null -ne $property.Value) {
                $url = Find-TunnelUrl -Value $property.Value
                if ($null -ne $url) {
                    return $url
                }
            }
        }
    }
    elseif ($Value -is [Array]) {
        foreach ($item in $Value) {
            if ($null -ne $item) {
                $url = Find-TunnelUrl -Value $item
                if ($null -ne $url) {
                    return $url
                }
            }
        }
    }
    elseif ($Value -is [string] -and $Value -match '^https://.+\.devtunnels\.ms') {
        return $Value
    }
    return $null
}

function Invoke-NativeAllowFailure {
    param(
        [Parameter(Mandatory)] [string] $FilePath,
        [Parameter(Mandatory)] [string[]] $ArgumentList
    )
    $previous = $PSNativeCommandUseErrorActionPreference
    try {
        $PSNativeCommandUseErrorActionPreference = $false
        $output = & $FilePath @ArgumentList 2>&1
        $exitCode = $LASTEXITCODE
    }
    finally {
        $PSNativeCommandUseErrorActionPreference = $previous
    }
    return [PSCustomObject]@{
        ExitCode = $exitCode
        Output = @($output)
    }
}

function Assert-AzureLogin {
    $az = Get-Command az -CommandType Application -ErrorAction Stop | Select-Object -First 1
    try {
        & $az.Source account show --subscription $Subscription --output json | Out-Null
    }
    catch {
        throw "Azure CLI is not authenticated for subscription '$Subscription'. Run 'az login' and rerun this command."
    }
    & $az.Source account set --subscription $Subscription
    return $az.Source
}

function Assert-DevTunnelLogin {
    param([Parameter(Mandatory)] [string] $DevTunnel)
    $user = & $DevTunnel user show --json | ConvertFrom-Json -ErrorAction Stop
    if ($user.PSObject.Properties.Name -contains 'status' -and [string]$user.status -ieq 'Not logged in') {
        throw "Microsoft Dev Tunnels is not logged in. Run 'devtunnel user login' interactively, then rerun this command."
    }
}

<#
Determines whether configuration belongs to the requested deployment identity.
Legacy configurations without a subscription continue to match by stack name.
#>
function Test-ConfigMatchesStack {
    param(
        [Parameter(Mandatory)] [Collections.IDictionary] $Config,
        [Parameter(Mandatory)] [string] $Stack
    )
    $configuredStack = [string](Get-ConfigValue -Config $Config -Name stackName -Default '')
    if ($configuredStack -ine $Stack) {
        return $false
    }

    $configuredSubscription = [string](Get-ConfigValue -Config $Config -Name subscription -Default '')
    return [string]::IsNullOrWhiteSpace($configuredSubscription) -or
        $configuredSubscription -ieq $Subscription
}

<#
Checks tunnel availability without converting authentication or connectivity
failures into a not-found result.
#>
function Test-DevTunnelExists {
    param(
        [Parameter(Mandatory)] [string] $DevTunnel,
        [Parameter(Mandatory)] [string] $TunnelId
    )
    $shown = Invoke-NativeAllowFailure -FilePath $DevTunnel -ArgumentList @('show', $TunnelId, '--json')
    if ($shown.ExitCode -eq 0) {
        return $true
    }

    $details = $shown.Output -join [Environment]::NewLine
    if ($details -match '(?i)(?:not found|\b404\b)') {
        return $false
    }
    throw "Failed to look up Dev Tunnel '$TunnelId'.`n$details"
}

function Get-OrCreateTunnel {
    param(
        [Parameter(Mandatory)] [string] $DevTunnel,
        [Parameter(Mandatory)] [Collections.IDictionary] $Config
    )
    Assert-DevTunnelLogin -DevTunnel $DevTunnel
    $existingId = [string](Get-ConfigValue -Config $Config -Name tunnelId -Default '')
    if (-not [string]::IsNullOrWhiteSpace($existingId) -and
        (Test-ConfigMatchesStack -Config $Config -Stack $StackName)
    ) {
        if (Test-DevTunnelExists -DevTunnel $DevTunnel -TunnelId $existingId) {
            return $existingId
        }
    }

    $created = & $DevTunnel create --allow-anonymous --description "cargo-aprz $StackName" --json |
        ConvertFrom-Json -ErrorAction Stop
    $tunnelId = Find-TunnelValue -Value $created -Name tunnelId
    if ([string]::IsNullOrWhiteSpace($tunnelId)) {
        throw 'Dev Tunnels did not return a tunnel ID.'
    }
    return $tunnelId
}

function Set-TunnelPort {
    param(
        [Parameter(Mandatory)] [string] $DevTunnel,
        [Parameter(Mandatory)] [string] $TunnelId,
        [Parameter(Mandatory)] [int] $Port
    )
    $portResult = Invoke-NativeAllowFailure -FilePath $DevTunnel -ArgumentList @('port', 'create', $TunnelId, '--port-number', [string]$Port, '--protocol', 'http', '--json')
    if ($portResult.ExitCode -ne 0) {
        $existing = Invoke-NativeAllowFailure -FilePath $DevTunnel -ArgumentList @('port', 'show', $TunnelId, '--port-number', [string]$Port, '--json')
        if ($existing.ExitCode -ne 0) {
            throw "Failed to create Dev Tunnel port $Port.`n$($portResult.Output -join [Environment]::NewLine)"
        }
    }
}

function Get-TunnelUrl {
    param(
        [Parameter(Mandatory)] [string] $DevTunnel,
        [Parameter(Mandatory)] [string] $TunnelId,
        [Parameter(Mandatory)] [int] $Port
    )
    $show = & $DevTunnel port show $TunnelId --port-number $Port --json | ConvertFrom-Json -ErrorAction Stop
    $url = Find-TunnelUrl -Value $show
    $parsed = $null
    if ($null -ne $url -and [Uri]::TryCreate($url, [UriKind]::Absolute, [ref]$parsed)) {
        return $parsed.AbsoluteUri.TrimEnd('/')
    }
    throw "The Dev Tunnel port $Port has no HTTPS devtunnels.ms URL. Run 'devtunnel show $TunnelId --json' to inspect it."
}

if ($Destroy) {
    $config = Read-ExistingConfig
    $tunnelId = [string](Get-ConfigValue -Config $config -Name tunnelId -Default '')
    $configMatchesStack = Test-ConfigMatchesStack -Config $config -Stack $StackName

    if ([string]::IsNullOrWhiteSpace($Subscription) -and -not $WhatIfPreference) {
        throw 'Subscription is required when destroying a development stack.'
    }

    if ($PSCmdlet.ShouldProcess($resourceGroupName, 'Delete full local development stack and Dev Tunnel') -and
        ($Force -or $PSCmdlet.ShouldContinue("Delete '$resourceGroupName' and its configured Dev Tunnel?", 'Confirm stack deletion'))
    ) {
        $az = Assert-AzureLogin
        $devTunnel = Get-Command devtunnel -CommandType Application -ErrorAction SilentlyContinue |
            Select-Object -First 1
        if ($configMatchesStack -and -not [string]::IsNullOrWhiteSpace($tunnelId)) {
            if ($null -eq $devTunnel) {
                throw "Dev Tunnel '$tunnelId' is configured, but the devtunnel CLI is unavailable. Install the Microsoft Dev Tunnels CLI before destroying this stack."
            }
            Assert-DevTunnelLogin -DevTunnel $devTunnel.Source
            if (Test-DevTunnelExists -DevTunnel $devTunnel.Source -TunnelId $tunnelId) {
                & $devTunnel.Source delete $tunnelId
            }
        }

        $groupExists = ([string](& $az group exists --name $resourceGroupName --output tsv)).Trim()
        if ($groupExists -eq 'true') {
            & $az group delete --name $resourceGroupName --yes
        }

        if ($configMatchesStack) {
            Write-DevConfig -Config (New-MinimalConfig)
        }
        if ($configMatchesStack) {
            Write-Output "Removed '$resourceGroupName' and reset local configuration to Azurite mode."
        }
        else {
            Write-Output "Removed '$resourceGroupName'."
        }
    }
    return
}

if ($WithFrontDoor -and $NoFrontDoor) {
    throw '-WithFrontDoor and -NoFrontDoor cannot be used together.'
}

$config = Read-ExistingConfig
if ($PSCmdlet.ShouldProcess($resourceGroupName, 'Deploy full local development stack and Dev Tunnel')) {
    $az = Assert-AzureLogin
    $devTunnel = Get-Command devtunnel -CommandType Application -ErrorAction Stop |
        Select-Object -First 1
    $tunnelId = Get-OrCreateTunnel -DevTunnel $devTunnel.Source -Config $config
    $apiPort = Get-ApiPort -Config $config
    Set-TunnelPort -DevTunnel $devTunnel.Source -TunnelId $tunnelId -Port $apiPort
    $directTunnelUrl = Get-TunnelUrl -DevTunnel $devTunnel.Source -TunnelId $tunnelId -Port $apiPort
    $devTunnelHost = ([Uri]$directTunnelUrl).Host
    $developerPrincipalObjectId = (& $az ad signed-in-user show --query id --output tsv).Trim()

    & $az group create --name $resourceGroupName --location $Location | Out-Null
    $deployment = & $az deployment group create `
        --resource-group $resourceGroupName `
        --name "aprz-dev-$StackName" `
        --template-file $templatePath `
        --parameters `
        "stackName=$StackName" `
        "location=$Location" `
        "developerPrincipalObjectId=$developerPrincipalObjectId" `
        "withFrontDoor=$($WithFrontDoor.IsPresent.ToString().ToLowerInvariant())" `
        "devTunnelHost=$devTunnelHost" `
        --output json | ConvertFrom-Json -ErrorAction Stop

    $outputs = $deployment.properties.outputs
    $minimal = New-MinimalConfig
    foreach ($key in $config.Keys) {
        if ($minimal.Contains($key)) {
            $minimal[$key] = $config[$key]
        }
    }
    $minimal.mode = 'full'
    $minimal.fullStack = $true
    $minimal.stackName = $StackName
    $minimal.subscription = $Subscription
    $minimal.resourceGroup = $resourceGroupName
    $minimal.storageAccount = [string]$outputs.storageAccountName.value
    $minimal.storageContainer = 'aprz'
    $minimal.storageKey = ''
    $minimal.tunnelId = $tunnelId
    $minimal.directTunnelUrl = $directTunnelUrl
    $minimal.otlpLogsEndpoint = [string]$outputs.otlpLogsEndpoint.value
    $minimal.workspaceLogsPortalUrl = [string]$outputs.workspaceLogsPortalUrl.value
    $minimal.frontDoorUrl = if ($WithFrontDoor) {
        "https://$([string]$outputs.afdEndpointHostName.value)"
    }
    else {
        ''
    }
    Write-DevConfig -Config $minimal

    Write-Output "Full local stack deployed to '$resourceGroupName'."
    Write-Output "Local URL: http://127.0.0.1:$apiPort"
    Write-Output "Dev Tunnel URL: $directTunnelUrl"
    if ($WithFrontDoor) {
        Write-Output "Azure Front Door URL: $($minimal.frontDoorUrl)"
    }
    Write-Output "Log Analytics Logs: $($minimal.workspaceLogsPortalUrl)"
}
