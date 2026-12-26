targetScope = 'resourceGroup'

@description('Environment suffix used by the Fact Service resource names.')
@minLength(1)
@maxLength(16)
param environmentName string

@description('Azure region for the Fact Service resources.')
param location string = resourceGroup().location

@description('Container image tag to deploy from the dedicated registry.')
@minLength(1)
param imageTag string

@description('Optional immutable image digest (sha256:...) to deploy. When empty, falls back to imageTag.')
param imageDigest string = ''

@description('Container image repository in the dedicated registry.')
param imageRepository string = 'cargo-aprz-backend'

@description('Whether to provision compute and public routing. Disable for the registry bootstrap pass.')
param deployCompute bool = true

@description('Optional crate-name prefixes passed to the ingest job. Leave empty to ingest the full crates.io catalog.')
param filterCrates string[] = []

@description('Daily ingest schedule in cron format.')
param ingestSchedule string = '0 2 * * *'

@description('Daily refresh sweep schedule in cron format.')
param refreshSchedule string = '0 3 * * *'

var normalizedEnvironmentName = toLower(replace(environmentName, '-', ''))
var resourceSuffix = uniqueString(subscription().id, resourceGroup().id, environmentName)
var registryName = take('aprz${normalizedEnvironmentName}${resourceSuffix}', 50)
var storageAccountName = take('aprz${normalizedEnvironmentName}${resourceSuffix}', 24)
var storageContainerName = 'aprz'
var workloadIdentityName = 'aprz-${environmentName}-workload'
var environmentResourceName = 'aprz-${environmentName}-cae'
var workspaceName = 'aprz-${environmentName}-logs'
var imageName = empty(imageDigest)
  ? '${registry.properties.loginServer}/${imageRepository}:${imageTag}'
  : '${registry.properties.loginServer}/${imageRepository}@${imageDigest}'
var storageRoleDefinitionIds = [
  // Storage Blob Data Contributor
  'ba92f5b4-2d11-453d-a403-e96b0029c9fe'
  // Storage Table Data Contributor
  '0a9a7e1f-b9d0-4cc4-a60d-0319b160aaa3'
  // Storage Queue Data Contributor
  '974c5e8b-45b9-4653-ba55-5f855dd0fb88'
]
var ingestFilterArguments = flatten(map(filterCrates, crateName => [
  '--filter-crates'
  crateName
]))
var workerRateLimitKql = replace('''
ContainerAppConsoleLogs_CL
| where ContainerAppName_s == '__WORKER_APP_NAME__'
| where Log_s has_any ('worker job deferred', 'moved to poison')
| project TimeGenerated, Log_s
| order by TimeGenerated desc
| take 200
''', '__WORKER_APP_NAME__', 'aprz-${environmentName}-worker')

resource registry 'Microsoft.ContainerRegistry/registries@2023-11-01-preview' = {
  name: registryName
  location: location
  sku: {
    name: 'Basic'
  }
  properties: {
    adminUserEnabled: false
  }
}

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
    // Fact Service workloads use their managed identity and never receive a storage key.
    allowSharedKeyAccess: false
    defaultToOAuthAuthentication: true
    minimumTlsVersion: 'TLS1_2'
    supportsHttpsTrafficOnly: true
  }
}

resource workloadIdentity 'Microsoft.ManagedIdentity/userAssignedIdentities@2023-01-31' = {
  name: workloadIdentityName
  location: location
}

resource registryPullAssignment 'Microsoft.Authorization/roleAssignments@2022-04-01' = {
  name: guid(registry.id, workloadIdentity.id, 'AcrPull')
  scope: registry
  properties: {
    principalId: workloadIdentity.properties.principalId
    principalType: 'ServicePrincipal'
    roleDefinitionId: subscriptionResourceId('Microsoft.Authorization/roleDefinitions', '7f951dda-4ed3-4680-a7ca-43fe172d538d')
  }
}

resource storageRoleAssignments 'Microsoft.Authorization/roleAssignments@2022-04-01' = [
  for roleDefinitionId in storageRoleDefinitionIds: {
    name: guid(storage.id, workloadIdentity.id, roleDefinitionId)
    scope: storage
    properties: {
      principalId: workloadIdentity.properties.principalId
      principalType: 'ServicePrincipal'
      roleDefinitionId: subscriptionResourceId('Microsoft.Authorization/roleDefinitions', roleDefinitionId)
    }
  }
]

resource workspace 'Microsoft.OperationalInsights/workspaces@2023-09-01' = if (deployCompute) {
  name: workspaceName
  location: location
  properties: {
    retentionInDays: 30
    sku: {
      name: 'PerGB2018'
    }
  }
}

resource containerAppsEnvironment 'Microsoft.App/managedEnvironments@2024-03-01' = if (deployCompute) {
  name: environmentResourceName
  location: location
  properties: {
    appLogsConfiguration: {
      destination: 'log-analytics'
      logAnalyticsConfiguration: {
        customerId: workspace!.properties.customerId
        sharedKey: workspace!.listKeys().primarySharedKey
      }
    }
  }
}

resource apiApp 'Microsoft.App/containerApps@2025-02-02-preview' = if (deployCompute) {
  name: 'aprz-${environmentName}-api'
  location: location
  dependsOn: [
    registryPullAssignment
    storageRoleAssignments
  ]
  identity: {
    type: 'UserAssigned'
    userAssignedIdentities: {
      '${workloadIdentity.id}': {}
    }
  }
  properties: {
    environmentId: containerAppsEnvironment.id
    configuration: {
      activeRevisionsMode: 'Single'
      ingress: {
        external: true
        targetPort: 8080
        transport: 'auto'
        allowInsecure: false
      }
      registries: [
        {
          server: registry.properties.loginServer
          identity: workloadIdentity.id
        }
      ]
    }
    template: {
      containers: [
        {
          name: 'api'
          image: imageName
          args: [
            'serve-api'
            '--storage-account'
            storage.name
            '--storage-container'
            storageContainerName
            '--listen'
            '0.0.0.0:8080'
          ]
          env: [
            {
              name: 'AZURE_CLIENT_ID'
              value: workloadIdentity.properties.clientId
            }
            {
              name: 'APRZ_AFD_ID'
              value: frontDoor!.properties.frontDoorId
            }
          ]
          resources: {
            cpu: json('1.0')
            memory: '2Gi'
          }
          probes: [
            {
              type: 'Startup'
              httpGet: {
                path: '/healthz'
                port: 8080
              }
              periodSeconds: 30
              failureThreshold: 10
            }
            {
              type: 'Liveness'
              httpGet: {
                path: '/healthz'
                port: 8080
                scheme: 'HTTP'
              }
              initialDelaySeconds: 10
              periodSeconds: 30
              timeoutSeconds: 5
              failureThreshold: 3
            }
            {
              type: 'Readiness'
              httpGet: {
                path: '/healthz'
                port: 8080
                scheme: 'HTTP'
              }
              initialDelaySeconds: 3
              periodSeconds: 10
              timeoutSeconds: 5
              failureThreshold: 3
            }
          ]
        }
      ]
      scale: {
        minReplicas: 1
        maxReplicas: 10
        rules: [
          {
            name: 'http'
            http: {
              metadata: {
                concurrentRequests: '20'
              }
            }
          }
        ]
      }
    }
  }
}

resource workerApp 'Microsoft.App/containerApps@2025-02-02-preview' = if (deployCompute) {
  name: 'aprz-${environmentName}-worker'
  location: location
  dependsOn: [
    registryPullAssignment
    storageRoleAssignments
  ]
  identity: {
    type: 'UserAssigned'
    userAssignedIdentities: {
      '${workloadIdentity.id}': {}
    }
  }
  properties: {
    environmentId: containerAppsEnvironment.id
    configuration: {
      activeRevisionsMode: 'Single'
      registries: [
        {
          server: registry.properties.loginServer
          identity: workloadIdentity.id
        }
      ]
    }
    template: {
      containers: [
        {
          name: 'worker'
          image: imageName
          args: [
            'run-worker'
            '--storage-account'
            storage.name
            '--storage-container'
            storageContainerName
          ]
          env: [
            {
              name: 'AZURE_CLIENT_ID'
              value: workloadIdentity.properties.clientId
            }
          ]
          resources: {
            cpu: json('1')
            memory: '2Gi'
          }
        }
      ]
      scale: {
        minReplicas: 0
        maxReplicas: 10
        rules: [
          {
            name: 'ondemand'
            custom: {
              type: 'azure-queue'
              metadata: {
                queueName: 'jobs-ondemand'
                accountName: storage.name
                queueLength: '1'
              }
              identity: workloadIdentity.id
            }
          }
          {
            name: 'refresh'
            custom: {
              type: 'azure-queue'
              metadata: {
                queueName: 'jobs-refresh'
                accountName: storage.name
                queueLength: '5'
              }
              identity: workloadIdentity.id
            }
          }
        ]
      }
    }
  }
}

resource ingestJob 'Microsoft.App/jobs@2025-02-02-preview' = if (deployCompute) {
  name: 'aprz-${environmentName}-ingest'
  location: location
  dependsOn: [
    registryPullAssignment
    storageRoleAssignments
  ]
  identity: {
    type: 'UserAssigned'
    userAssignedIdentities: {
      '${workloadIdentity.id}': {}
    }
  }
  properties: {
    environmentId: containerAppsEnvironment.id
    configuration: {
      triggerType: 'Schedule'
      replicaTimeout: 14400
      replicaRetryLimit: 1
      scheduleTriggerConfig: {
        cronExpression: ingestSchedule
        parallelism: 1
        replicaCompletionCount: 1
      }
      registries: [
        {
          server: registry.properties.loginServer
          identity: workloadIdentity.id
        }
      ]
    }
    template: {
      containers: [
        {
          name: 'ingest'
          image: imageName
          args: concat([
            'run-ingest'
            '--storage-account'
            storage.name
            '--storage-container'
            storageContainerName
          ], ingestFilterArguments)
          env: [
            {
              name: 'AZURE_CLIENT_ID'
              value: workloadIdentity.properties.clientId
            }
          ]
          resources: {
            // Maximum Consumption workload profile allocation for streaming crates.io dump ingestion.
            cpu: json('2')
            memory: '4Gi'
          }
        }
      ]
    }
  }
}

resource refreshJob 'Microsoft.App/jobs@2025-02-02-preview' = if (deployCompute) {
  name: 'aprz-${environmentName}-refresh'
  location: location
  dependsOn: [
    registryPullAssignment
    storageRoleAssignments
  ]
  identity: {
    type: 'UserAssigned'
    userAssignedIdentities: {
      '${workloadIdentity.id}': {}
    }
  }
  properties: {
    environmentId: containerAppsEnvironment.id
    configuration: {
      triggerType: 'Schedule'
      replicaTimeout: 7200
      replicaRetryLimit: 1
      scheduleTriggerConfig: {
        cronExpression: refreshSchedule
        parallelism: 1
        replicaCompletionCount: 1
      }
      registries: [
        {
          server: registry.properties.loginServer
          identity: workloadIdentity.id
        }
      ]
    }
    template: {
      containers: [
        {
          name: 'refresh'
          image: imageName
          args: [
            'run-refresh-sweep'
            '--storage-account'
            storage.name
            '--storage-container'
            storageContainerName
          ]
          env: [
            {
              name: 'AZURE_CLIENT_ID'
              value: workloadIdentity.properties.clientId
            }
          ]
          resources: {
            cpu: json('0.25')
            memory: '0.5Gi'
          }
        }
      ]
    }
  }
}

resource frontDoor 'Microsoft.Cdn/profiles@2023-05-01' = if (deployCompute) {
  name: 'aprz-${environmentName}-afd'
  location: 'global'
  sku: {
    name: 'Standard_AzureFrontDoor'
  }
}

resource frontDoorDiagnostics 'Microsoft.Insights/diagnosticSettings@2021-05-01-preview' = if (deployCompute) {
  name: 'workspace'
  scope: frontDoor
  properties: {
    workspaceId: workspace!.id
    logs: [
      {
        category: 'FrontDoorAccessLog'
        enabled: true
      }
      {
        category: 'FrontDoorHealthProbeLog'
        enabled: true
      }
    ]
  }
}

resource endpoint 'Microsoft.Cdn/profiles/afdEndpoints@2023-05-01' = if (deployCompute) {
  parent: frontDoor
  name: 'aprz-${environmentName}'
  location: 'global'
  properties: {
    enabledState: 'Enabled'
  }
}

resource originGroup 'Microsoft.Cdn/profiles/originGroups@2023-05-01' = if (deployCompute) {
  parent: frontDoor
  name: 'api'
  properties: {
    // A single public API origin needs only deterministic load-balancing values.
    loadBalancingSettings: {
      additionalLatencyInMilliseconds: 50
      sampleSize: 4
      successfulSamplesRequired: 3
    }
    healthProbeSettings: {
      probePath: '/healthz'
      probeProtocol: 'Https'
      probeRequestType: 'GET'
      probeIntervalInSeconds: 120
    }
  }
}

resource origin 'Microsoft.Cdn/profiles/originGroups/origins@2023-05-01' = if (deployCompute) {
  parent: originGroup
  name: 'api'
  properties: {
    hostName: apiApp!.properties.configuration.ingress.fqdn
    originHostHeader: apiApp!.properties.configuration.ingress.fqdn
    priority: 1
    weight: 1000
    httpPort: 80
    httpsPort: 443
    enabledState: 'Enabled'
    enforceCertificateNameCheck: true
  }
}

resource route 'Microsoft.Cdn/profiles/afdEndpoints/routes@2023-05-01' = if (deployCompute) {
  parent: endpoint
  name: 'api'
  dependsOn: [
    origin
  ]
  properties: {
    originGroup: {
      id: originGroup.id
    }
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
    // The origin Cache-Control header supplies edge freshness for each status envelope.
    cacheConfiguration: {
      queryStringCachingBehavior: 'IgnoreQueryString'
    }
  }
}

resource queryPack 'Microsoft.OperationalInsights/queryPacks@2019-09-01' = if (deployCompute) {
  name: 'aprz-${environmentName}-queries'
  location: location
  properties: {}
}

resource apiRequestsQuery 'Microsoft.OperationalInsights/queryPacks/queries@2019-09-01' = if (deployCompute) {
  parent: queryPack
  name: guid(queryPack.id, 'api-requests-and-errors')
  properties: {
    displayName: 'API requests and errors'
    body: '''
ContainerAppConsoleLogs_CL
| where Log_s has 'api request'
| extend status = toint(extract(@"status=(\d+)", 1, Log_s))
| extend artifact_status = extract(@"artifact_status=([^\s]+)", 1, Log_s)
| extend duration_ms = todouble(extract(@"duration_ms=([0-9.]+)", 1, Log_s))
| summarize
    requests = count(),
    server_errors = countif(status >= 500),
    p50_ms = percentile(duration_ms, 50),
    p95_ms = percentile(duration_ms, 95)
  by bin(TimeGenerated, 5m)
'''
    related: {
      categories: [
        'applications'
      ]
      resourceTypes: [
        'microsoft.operationalinsights/workspaces'
      ]
    }
  }
}

resource workerLifecycleQuery 'Microsoft.OperationalInsights/queryPacks/queries@2019-09-01' = if (deployCompute) {
  parent: queryPack
  name: guid(queryPack.id, 'worker-job-lifecycle')
  properties: {
    displayName: 'Worker job lifecycle'
    body: '''
ContainerAppConsoleLogs_CL
| where Log_s has 'worker job completed'
| extend job_kind = extract(@"job_kind=([^\s]+)", 1, Log_s)
| extend outcome = extract(@"outcome=([^\s]+)", 1, Log_s)
| extend duration_ms = todouble(extract(@"duration_ms=([0-9.]+)", 1, Log_s))
| summarize
    jobs = count(),
    p95_ms = percentile(duration_ms, 95)
  by job_kind, outcome, bin(TimeGenerated, 15m)
'''
    related: {
      categories: [
        'applications'
      ]
      resourceTypes: [
        'microsoft.operationalinsights/workspaces'
      ]
    }
  }
}

resource workerRateLimitQuery 'Microsoft.OperationalInsights/queryPacks/queries@2019-09-01' = if (deployCompute) {
  parent: queryPack
  name: guid(queryPack.id, 'worker-rate-limits-and-poison')
  properties: {
    displayName: 'Worker rate limits and poison jobs'
  body: workerRateLimitKql
    related: {
      categories: [
        'applications'
      ]
      resourceTypes: [
        'microsoft.operationalinsights/workspaces'
      ]
    }
  }
}

resource edgeCacheQuery 'Microsoft.OperationalInsights/queryPacks/queries@2019-09-01' = if (deployCompute) {
  parent: queryPack
  name: guid(queryPack.id, 'afd-edge-cache-and-status')
  properties: {
    displayName: 'Front Door edge cache and status'
    body: '''
AzureDiagnostics
| where Category == 'FrontDoorAccessLog'
| summarize requests = count()
  by bin(TimeGenerated, 5m), cacheStatus_s, httpStatusCode_s
'''
    related: {
      categories: [
        'applications'
      ]
      resourceTypes: [
        'microsoft.operationalinsights/workspaces'
      ]
    }
  }
}

resource scheduledJobQuery 'Microsoft.OperationalInsights/queryPacks/queries@2019-09-01' = if (deployCompute) {
  parent: queryPack
  name: guid(queryPack.id, 'scheduled-job-runs')
  properties: {
    displayName: 'Scheduled job runs'
    body: '''
ContainerAppConsoleLogs_CL
| where Log_s has_any (
    'run-ingest started',
    'run-ingest finished',
    'run-refresh-sweep started',
    'run-refresh-sweep finished',
    'run-retention'
  )
| project TimeGenerated, ContainerAppName_s, Log_s
| order by TimeGenerated desc
| take 200
'''
    related: {
      categories: [
        'applications'
      ]
      resourceTypes: [
        'microsoft.operationalinsights/workspaces'
      ]
    }
  }
}

resource warningsAndErrorsQuery 'Microsoft.OperationalInsights/queryPacks/queries@2019-09-01' = if (deployCompute) {
  parent: queryPack
  name: guid(queryPack.id, 'recent-warnings-and-errors')
  properties: {
    displayName: 'Recent warnings and errors'
    body: '''
ContainerAppConsoleLogs_CL
| where Log_s has_any (' WARN ', ' ERROR ')
| project TimeGenerated, ContainerAppName_s, Log_s
| order by TimeGenerated desc
| take 200
'''
    related: {
      categories: [
        'applications'
      ]
      resourceTypes: [
        'microsoft.operationalinsights/workspaces'
      ]
    }
  }
}

resource workbook 'Microsoft.Insights/workbooks@2023-06-01' = if (deployCompute) {
  name: guid(resourceGroup().id, 'aprz-workbook')
  location: location
  kind: 'shared'
  properties: {
    displayName: 'Fact Service (${environmentName})'
    category: 'workbook'
    sourceId: workspace!.id
    version: 'Notebook/1.0'
    serializedData: string({
      version: 'Notebook/1.0'
      items: [
        {
          type: 9
          content: {
            version: 'KqlParameterItem/1.0'
            parameters: [
              {
                id: guid(resourceGroup().id, 'aprz-workbook-time-range')
                name: 'TimeRange'
                label: 'Time range'
                type: 4
                isRequired: true
                // PT24H is represented by the workbook duration in milliseconds.
                value: {
                  durationMs: 86400000
                }
              }
            ]
          }
          name: 'parameters'
        }
        {
          type: 3
          content: {
            version: 'KqlItem/1.0'
            query: '''
ContainerAppConsoleLogs_CL
| where Log_s has 'api request'
| extend status = toint(extract(@"status=(\d+)", 1, Log_s))
| extend duration_ms = todouble(extract(@"duration_ms=([0-9.]+)", 1, Log_s))
| summarize
    requests = count(),
    server_errors = countif(status >= 500),
    p95_ms = percentile(duration_ms, 95)
  by bin(TimeGenerated, 5m)
'''
            size: 0
            queryType: 0
            resourceType: 'microsoft.operationalinsights/workspaces'
            visualization: 'timechart'
            timeContextFromParameter: 'TimeRange'
          }
          name: 'api-requests-and-latency'
        }
        {
          type: 3
          content: {
            version: 'KqlItem/1.0'
            query: '''
ContainerAppConsoleLogs_CL
| where Log_s has 'worker job completed'
| extend job_kind = extract(@"job_kind=([^\s]+)", 1, Log_s)
| extend outcome = extract(@"outcome=([^\s]+)", 1, Log_s)
| summarize jobs = count() by bin(TimeGenerated, 15m), job_kind, outcome
| render timechart
'''
            size: 0
            queryType: 0
            resourceType: 'microsoft.operationalinsights/workspaces'
            visualization: 'barchart'
            timeContextFromParameter: 'TimeRange'
          }
          name: 'worker-job-outcomes'
        }
        {
          type: 3
          content: {
            version: 'KqlItem/1.0'
            query: workerRateLimitKql
            size: 0
            queryType: 0
            resourceType: 'microsoft.operationalinsights/workspaces'
            visualization: 'table'
            timeContextFromParameter: 'TimeRange'
          }
          name: 'worker-rate-limits-and-poison'
        }
        {
          type: 3
          content: {
            version: 'KqlItem/1.0'
            query: '''
AzureDiagnostics
| where Category == 'FrontDoorAccessLog'
| summarize requests = count()
  by bin(TimeGenerated, 5m), cacheStatus_s, httpStatusCode_s
| render timechart
'''
            size: 0
            queryType: 0
            resourceType: 'microsoft.operationalinsights/workspaces'
            visualization: 'timechart'
            timeContextFromParameter: 'TimeRange'
          }
          name: 'front-door-edge-cache-and-status'
        }
        {
          type: 3
          content: {
            version: 'KqlItem/1.0'
            query: '''
ContainerAppConsoleLogs_CL
| where Log_s has_any (
    'run-ingest started',
    'run-ingest finished',
    'run-refresh-sweep started',
    'run-refresh-sweep finished',
    'run-retention'
  )
| project TimeGenerated, ContainerAppName_s, Log_s
| order by TimeGenerated desc
| take 200
'''
            size: 0
            queryType: 0
            resourceType: 'microsoft.operationalinsights/workspaces'
            visualization: 'table'
            timeContextFromParameter: 'TimeRange'
          }
          name: 'scheduled-job-runs'
        }
        {
          type: 3
          content: {
            version: 'KqlItem/1.0'
            query: '''
ContainerAppConsoleLogs_CL
| where Log_s has_any (' WARN ', ' ERROR ')
| project TimeGenerated, ContainerAppName_s, Log_s
| order by TimeGenerated desc
| take 200
'''
            size: 0
            queryType: 0
            resourceType: 'microsoft.operationalinsights/workspaces'
            visualization: 'table'
            timeContextFromParameter: 'TimeRange'
          }
          name: 'recent-warnings-and-errors'
        }
      ]
    })
  }
}

output acrName string = registry.name
output acrLoginServer string = registry.properties.loginServer
output storageAccountName string = storage.name
output apiFqdn string = apiApp.?properties.configuration.ingress.fqdn ?? ''
output afdEndpointHostName string = endpoint.?properties.hostName ?? ''
output ingestJobName string = ingestJob.?name ?? ''
output refreshJobName string = refreshJob.?name ?? ''
output queryPackId string = queryPack.?id ?? ''
output workbookId string = workbook.?id ?? ''
output workbookPortalUrl string = deployCompute ? '${environment().portal}/#@/resource${workbook!.id}' : ''
output queryPackPortalUrl string = deployCompute ? '${environment().portal}/#@/resource${queryPack!.id}' : ''
