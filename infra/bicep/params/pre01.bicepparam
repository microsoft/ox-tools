using '../main.bicep'

param environmentName = 'pre01'
param location = 'westus2'
param imageTag = 'bootstrap'
param deployCompute = true
param filterCrates = []
param ingestSchedule = '0 2 * * *'
param refreshSchedule = '0 3 * * *'
