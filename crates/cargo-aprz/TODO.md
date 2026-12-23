# Deferred operational work

This file records operational automation that remains intentionally outside the current manual environment.

## GitHub Actions OIDC CI/CD

- [ ] Add GitHub Actions authentication through per-environment Microsoft identity service Managed Identities.
- [ ] Bind deployment permissions to the `staging`, `production`, and ephemeral GitHub environments.
- [ ] Restrict environment use to approved branches and policies.
- [ ] Keep test-only jobs free of Azure deployment credentials.

## Staging-to-production promotion

- [ ] Build and push once to ACR.
- [ ] Deploy the immutable image digest to `staging`.
- [ ] Run `/healthz` and end-to-end `cargo-aprz` smoke tests.
- [ ] Promote the exact tested digest to `prod` after the configured approval.

## Deployment slot swaps

- [ ] Add an API App Service deployment slot on an appropriate production SKU.
- [ ] Share the required user-assigned identities and application settings with the slot.
- [ ] Warm `/healthz` and verify a smoke request before swapping.
- [ ] Preserve Worker and scheduled-job ownership during the API swap.

## Custom DNS and managed TLS

- [ ] Configure the public DNS CNAME and `_dnsauth` validation record.
- [ ] Enable Azure Front Door managed certificates.
- [ ] Alert when certificate validation or renewal fails.

## Automated pull-request environments

- [ ] Create trusted same-repository workflows for `rg-aprz-pr-<number>` resource groups.
- [ ] Use deterministic `uniqueString(resourceGroup().id)` resource naming.
- [ ] Make Front Door optional for each pull-request environment.
- [ ] Use manual job schedules so pull-request environments do not run continuous upstream collection.
- [ ] Use a shared preview Key Vault to avoid soft-delete naming collisions.
- [ ] Add a daily reaper for preview resource groups older than seven days.
