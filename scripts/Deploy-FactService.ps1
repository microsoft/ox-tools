# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

#Requires -Version 7.6

[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)]
    [ValidatePattern('^[a-z0-9](?:[a-z0-9-]{0,14}[a-z0-9])?$')]
    [string] $Environment,

    [Parameter(Mandatory)]
    [string] $Location,

    [Parameter(Mandatory)]
    [string] $ImageTag,

    [Parameter()]
    [string] $Subscription = '',

    [Parameter()]
    [ValidateSet('Acr', 'Docker')]
    [string] $BuildMode = 'Acr',

    [Parameter()]
    [switch] $SkipImageBuild,

    [Parameter()]
    [switch] $RunIngestNow,

    [Parameter()]
    [string[]] $FilterCrates = @()
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$repositoryRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$templatePath = Join-Path $repositoryRoot 'infra\bicep\main.bicep'
$dockerfilePath = 'crates\cargo-aprz-backend\Dockerfile'
$resourceGroupName = "aprz-$Environment"
$imageRepository = 'cargo-aprz-backend'
$bootstrapDeploymentName = "aprz-$Environment-bootstrap"
$computeDeploymentName = "aprz-$Environment"

function Get-CommandPath {
    param([Parameter(Mandatory)] [string] $Name)
    $command = Get-Command $Name -CommandType Application -ErrorAction Stop | Select-Object -First 1
    return $command.Source
}

function Get-DeploymentOutput {
    param(
        [Parameter(Mandatory)] [string] $Az,
        [Parameter(Mandatory)] [string] $ResourceGroup,
        [Parameter(Mandatory)] [string] $Deployment,
        [Parameter(Mandatory)] [string] $Name
    )
    $value = & $Az deployment group show `
        --resource-group $ResourceGroup `
        --name $Deployment `
        --query "properties.outputs.$Name.value" `
        --output tsv
    if ([string]::IsNullOrWhiteSpace($value)) {
        throw "Deployment '$Deployment' did not produce output '$Name'."
    }
    return $value.Trim()
}

<#
.SYNOPSIS
Writes ARM deployment parameters to the temporary override file.
#>
function Set-DeploymentParameters {
    param(
        [Parameter(Mandatory)] [string] $Path,
        [Parameter(Mandatory)] [bool] $DeployCompute
    )
    $parameters = @{
        '$schema' = 'https://schema.management.azure.com/schemas/2019-04-01/deploymentParameters.json#'
        contentVersion = '1.0.0.0'
        parameters = @{
            environmentName = @{ value = $Environment }
            location = @{ value = $Location }
            imageTag = @{ value = $ImageTag }
            deployCompute = @{ value = $DeployCompute }
            filterCrates = @{ value = @($FilterCrates) }
        }
    }
    ConvertTo-Json -InputObject $parameters -Depth 4 -Compress | Set-Content -LiteralPath $Path -Encoding utf8 -NoNewline
}

$az = Get-CommandPath -Name 'az'
if (-not $PSCmdlet.ShouldProcess(
    "Fact Service environment '$Environment'",
    'Create or update the resource group, registry image, and deployment'
)) {
    return
}

& $az account show --output none
if (-not [string]::IsNullOrWhiteSpace($Subscription)) {
    & $az account set --subscription $Subscription
}

& $az group create --name $resourceGroupName --location $Location --output none

$tempParamsFile = Join-Path (
    [System.IO.Path]::GetTempPath()
) "aprz-$([System.Guid]::NewGuid()).parameters.json"
try {
    Set-DeploymentParameters -Path $tempParamsFile -DeployCompute $false
    & $az deployment group create `
        --resource-group $resourceGroupName `
        --name $bootstrapDeploymentName `
        --template-file $templatePath `
        --parameters "@$tempParamsFile" `
        --output none

    $acrName = Get-DeploymentOutput `
        -Az $az `
        -ResourceGroup $resourceGroupName `
        -Deployment $bootstrapDeploymentName `
        -Name 'acrName'
    $acrLoginServer = Get-DeploymentOutput `
        -Az $az `
        -ResourceGroup $resourceGroupName `
        -Deployment $bootstrapDeploymentName `
        -Name 'acrLoginServer'
    $imageName = "$imageRepository`:$ImageTag"

    if (-not $SkipImageBuild) {
        Push-Location -LiteralPath $repositoryRoot
        try {
            switch ($BuildMode) {
                'Acr' {
                    & $az acr build `
                        --registry $acrName `
                        --image $imageName `
                        --file $dockerfilePath `
                        --platform linux/amd64 `
                        .
                }
                'Docker' {
                    $docker = Get-CommandPath -Name 'docker'
                    $fullImageName = "$acrLoginServer/$imageName"
                    & $az acr login --name $acrName
                    & $docker build `
                        --file $dockerfilePath `
                        --tag $fullImageName `
                        --platform linux/amd64 `
                        .
                    & $docker push $fullImageName
                }
            }
        }
        finally {
            Pop-Location
        }
    }

    Set-DeploymentParameters -Path $tempParamsFile -DeployCompute $true
    & $az deployment group create `
        --resource-group $resourceGroupName `
        --name $computeDeploymentName `
        --template-file $templatePath `
        --parameters "@$tempParamsFile" `
        --output none

    $apiFqdn = Get-DeploymentOutput `
        -Az $az `
        -ResourceGroup $resourceGroupName `
        -Deployment $computeDeploymentName `
        -Name 'apiFqdn'
    $afdEndpointHostName = Get-DeploymentOutput `
        -Az $az `
        -ResourceGroup $resourceGroupName `
        -Deployment $computeDeploymentName `
        -Name 'afdEndpointHostName'
    $ingestJobName = Get-DeploymentOutput `
        -Az $az `
        -ResourceGroup $resourceGroupName `
        -Deployment $computeDeploymentName `
        -Name 'ingestJobName'

    if ($RunIngestNow) {
        & $az containerapp job start `
            --name $ingestJobName `
            --resource-group $resourceGroupName `
            --output none
        Write-Host "Started ingest job '$ingestJobName'."
    }

    Write-Host "API URL: https://$apiFqdn"
    Write-Host "Azure Front Door URL: https://$afdEndpointHostName"
}
finally {
    Remove-Item -LiteralPath $tempParamsFile -Force -ErrorAction SilentlyContinue
}
