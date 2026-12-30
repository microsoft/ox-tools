targetScope = 'resourceGroup'

@description('Developer-specific suffix used in resource names.')
@minLength(1)
@maxLength(32)
param stackName string

@description('Azure region for the developer Storage account.')
param location string = resourceGroup().location

@description('Entra object ID of the developer who can access Storage.')
param developerPrincipalObjectId string = ''

@description('Whether to create Azure Front Door routing to the Dev Tunnel.')
param withFrontDoor bool = false

@description('HTTPS hostname of the developer Dev Tunnel when Front Door is enabled.')
param devTunnelHost string = ''

var resourceSuffix = uniqueString(subscription().id, resourceGroup().id, stackName)
var normalizedStackName = toLower(replace(stackName, '-', ''))
// Reserve enough of the Storage name limit for the uniqueness suffix.
var storageAccountName = 'aprz${take(normalizedStackName, 7)}${resourceSuffix}'
var storageRoleDefinitionIds = [
  // Storage Blob Data Contributor
  'ba92f5b4-2d11-453d-a403-e96b0029c9fe'
  // Storage Table Data Contributor
  '0a9a7e1f-b9d0-4cc4-a60d-0319b160aaa3'
  // Storage Queue Data Contributor
  '974c5e8b-45b9-4653-ba55-5f855dd0fb88'
]
var frontDoorName = 'aprzdev-${stackName}-${resourceSuffix}'
var workspaceName = 'aprzdev-${stackName}-logs'
var dataCollectionEndpointName = 'aprzdev-${stackName}-dce'
var dataCollectionRuleName = 'aprzdev-${stackName}-dcr'

resource storage 'Microsoft.Storage/storageAccounts@2023-05-01' = {
  name: storageAccountName
  location: location
  sku: {
    name: 'Standard_LRS'
  }
  kind: 'StorageV2'
  properties: {
    accessTier: 'Hot'
    allowBlobPublicAccess: false
    // The backend and developer use Entra ID; storage keys are never available.
    allowSharedKeyAccess: false
    defaultToOAuthAuthentication: true
    minimumTlsVersion: 'TLS1_2'
    supportsHttpsTrafficOnly: true
  }
}

resource roleAssignments 'Microsoft.Authorization/roleAssignments@2022-04-01' = [
  for roleDefinitionId in storageRoleDefinitionIds: if (!empty(developerPrincipalObjectId)) {
    name: guid(storage.id, developerPrincipalObjectId, roleDefinitionId)
    scope: storage
    properties: {
      principalId: developerPrincipalObjectId
      principalType: 'User'
      roleDefinitionId: subscriptionResourceId('Microsoft.Authorization/roleDefinitions', roleDefinitionId)
    }
  }
]

resource workspace 'Microsoft.OperationalInsights/workspaces@2023-09-01' = {
  name: workspaceName
  location: location
  properties: {
    retentionInDays: 30
    sku: {
      name: 'PerGB2018'
    }
  }
}

resource dataCollectionEndpoint 'Microsoft.Insights/dataCollectionEndpoints@2024-03-11' = {
  name: dataCollectionEndpointName
  location: location
  properties: {
    networkAcls: {
      publicNetworkAccess: 'Enabled'
    }
  }
}

resource dataCollectionRule 'Microsoft.Insights/dataCollectionRules@2024-03-11' = {
  name: dataCollectionRuleName
  location: location
  properties: {
    dataCollectionEndpointId: dataCollectionEndpoint.id
    destinations: {
      logAnalytics: [
        {
          name: 'logAnalytics'
          workspaceResourceId: workspace.id
        }
      ]
    }
    dataFlows: [
      {
        streams: [
          'Microsoft-OTel-Logs'
        ]
        destinations: [
          'logAnalytics'
        ]
      }
    ]
    directDataSources: {
      otelLogs: [
        {
          name: 'otelLogs'
          streams: [
            'Microsoft-OTel-Logs'
          ]
          enrichWithResourceAttributes: [
            '*'
          ]
        }
      ]
    }
  }
}

resource dataCollectionRulePublisher 'Microsoft.Authorization/roleAssignments@2022-04-01' = if (!empty(developerPrincipalObjectId)) {
  name: guid(dataCollectionRule.id, developerPrincipalObjectId, 'MonitoringMetricsPublisher')
  scope: dataCollectionRule
  properties: {
    principalId: developerPrincipalObjectId
    principalType: 'User'
    roleDefinitionId: subscriptionResourceId('Microsoft.Authorization/roleDefinitions', '3913510d-42f4-4e42-8a64-420c390055eb')
  }
}

resource frontDoor 'Microsoft.Cdn/profiles@2023-05-01' = if (withFrontDoor) {
  name: frontDoorName
  location: 'global'
  sku: {
    name: 'Standard_AzureFrontDoor'
  }
}

resource endpoint 'Microsoft.Cdn/profiles/afdEndpoints@2023-05-01' = if (withFrontDoor) {
  parent: frontDoor
  name: 'aprz-dev-${resourceSuffix}'
  location: 'global'
  properties: {
    enabledState: 'Enabled'
  }
}

resource originGroup 'Microsoft.Cdn/profiles/originGroups@2023-05-01' = if (withFrontDoor) {
  parent: frontDoor
  name: 'dev-tunnel'
  properties: {
    // Front Door requires load-balancing values even for a single origin; these
    // defaults avoid introducing additional latency from custom sampling.
    loadBalancingSettings: {
      additionalLatencyInMilliseconds: 50
      sampleSize: 4
      successfulSamplesRequired: 3
    }
  }
  // A Dev Tunnel can be offline when the laptop is closed. Omitting health
  // probing prevents Front Door from degrading the origin during that state.
}

resource origin 'Microsoft.Cdn/profiles/originGroups/origins@2023-05-01' = if (withFrontDoor) {
  parent: originGroup
  name: 'dev-tunnel'
  properties: {
    // A single Dev Tunnel is the only origin, so fixed priority and weight are sufficient.
    hostName: devTunnelHost
    originHostHeader: devTunnelHost
    priority: 1
    weight: 1000
    httpPort: 80
    httpsPort: 443
    enabledState: 'Enabled'
    enforceCertificateNameCheck: true
  }
}

resource ruleSet 'Microsoft.Cdn/profiles/ruleSets@2023-05-01' = if (withFrontDoor) {
  parent: frontDoor
  name: 'DevTunnelAntiPhishing'
}

resource rule 'Microsoft.Cdn/profiles/ruleSets/rules@2023-05-01' = if (withFrontDoor) {
  parent: ruleSet
  name: 'SkipAntiPhishing'
  properties: {
    order: 1
    conditions: []
    actions: [
      {
        name: 'ModifyRequestHeader'
        parameters: {
          typeName: 'DeliveryRuleHeaderActionParameters'
          headerAction: 'Overwrite'
          headerName: 'X-Tunnel-Skip-AntiPhishing-Page'
          value: 'true'
        }
      }
    ]
  }
}

resource route 'Microsoft.Cdn/profiles/afdEndpoints/routes@2023-05-01' = if (withFrontDoor) {
  parent: endpoint
  name: 'api'
  dependsOn: [
    origin
    rule
  ]
  properties: {
    originGroup: {
      id: originGroup.id
    }
    ruleSets: [
      {
        id: ruleSet.id
      }
    ]
    supportedProtocols: [
      'Http'
      'Https'
    ]
    patternsToMatch: [
      '/*'
    ]
    forwardingProtocol: 'HttpsOnly'
    linkToDefaultDomain: 'Enabled'
    httpsRedirect: 'Enabled'
    // Omitting cacheDuration makes Front Door honor the origin Cache-Control policy.
    cacheConfiguration: {
      queryStringCachingBehavior: 'IgnoreQueryString'
    }
  }
}

output storageAccountName string = storage.name
output afdEndpointHostName string = endpoint.?properties.hostName ?? ''
output otlpLogsEndpoint string = '${dataCollectionEndpoint.properties.logsIngestion.endpoint}/dataCollectionRules/${dataCollectionRule.properties.immutableId}/streams/Microsoft-OTLP-Logs/otlp/v1/logs'
output workspaceLogsPortalUrl string = '${environment().portal}/#@/resource${workspace.id}/logs'
