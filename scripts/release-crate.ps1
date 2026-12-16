# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

#Requires -Version 7.6

<#
.SYNOPSIS
    Updates the version of a Rust crate and generates a CHANGELOG.md file based on git history.

.DESCRIPTION
    This script automates two main tasks for releasing a Rust crate in a workspace repository:
    1. Version Bump: Automatically increment the version (major, minor, or patch) or set a specific version.
    2. Changelog Generation: It generates a CHANGELOG.md file based on git commit history.

    By default, if neither -Version nor -Bump is specified, the script will bump the minor version
    and reset the patch version to 0 (e.g., 1.2.3 -> 1.3.0).

.PARAMETER CrateName
    The name of the crate to release. This should match the folder name inside the 'crates' directory.

.PARAMETER Version
    [Optional] The specific version to set (e.g., "1.2.3"). Can be specified with -Version or -v.
    Passing the crate's current, untagged version refreshes its generated changelog and README.
    Use -BackfillVersion for an already tagged release.
    This parameter is mutually exclusive with -Bump.

.PARAMETER Bump
    [Optional] The version component to bump: 'major', 'minor', or 'patch'. Can be specified with -Bump or -b.
    - major: Increments the major version and resets minor and patch to 0 (e.g., 1.2.3 -> 2.0.0)
    - minor: Increments the minor version and resets patch to 0 (e.g., 1.2.3 -> 1.3.0)
    - patch: Increments the patch version (e.g., 1.2.3 -> 1.2.4)
    This parameter is mutually exclusive with -Version.

.PARAMETER BackfillVersion
    [Optional] Reconstructs the changelog section for an existing tagged version without updating
    crate versions or README files. The first semantic version uses the crate's complete history
    through that tag; later versions use the preceding semantic-version tag as the lower bound.
    This parameter is mutually exclusive with -Version and -Bump.

.EXAMPLE
    # Increment the minor version for 'my-crate' (default behavior)
    .\release-crate.ps1 "my-crate"

.EXAMPLE
    # Set a specific version for 'my-crate'
    .\release-crate.ps1 my-crate -Version "2.5.0"

.EXAMPLE
    # Bump the major version for 'my-crate'
    .\release-crate.ps1 my-crate -Bump major

.EXAMPLE
    # Bump the patch version for 'my-crate'
    .\release-crate.ps1 my-crate -b patch

.EXAMPLE
    # Reconstruct the changelog section for an existing tagged release
    .\release-crate.ps1 my-crate -BackfillVersion "1.2.3"
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [string]$CrateName,

    [Parameter(Mandatory = $false)]
    [Alias('v')]
    [string]$Version,

    [Parameter(Mandatory = $false)]
    [Alias('b')]
    [ValidateSet('major', 'minor', 'patch')]
    [string]$Bump,

    [Parameter(Mandatory = $false)]
    [string]$BackfillVersion
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

# --- CONFIGURATION ---

# Maps commit types (e.g., 'chore') to a common group key (e.g., 'task').
$script:TypeGroupMapping = @{
    'chore' = 'task';
    'doc'   = 'docs';
    'misc'  = 'miscellaneous';
}

# Maps the final group key to a user-friendly header in the changelog.
$script:HeaderNameMapping = @{
    'breaking'      = '⚠️ Breaking';
    'build'         = '🏗️ Build System';
    'ci'            = '🔄 Continuous Integration';
    'docs'          = '📚 Documentation';
    'feat'          = '✨ Features';
    'fix'           = '🐛 Bug Fixes';
    'miscellaneous' = '🧩 Miscellaneous';
    'perf'          = '⚡ Performance';
    'refactor'      = '♻️ Code Refactoring';
    'style'         = '🎨 Styling';
    'task'          = '✔️ Tasks';
}

# Defines the preferred order for commit type sections in the changelog.
$script:TypeOrder = @('breaking', 'feat', 'fix', 'perf', 'docs', 'task', 'refactor', 'build', 'ci', 'style')

# Defines commit types that should be excluded from the changelog.
$script:IgnoredTypes = @('test')

# --- COMPILED REGEX PATTERNS ---

# Pattern for conventional commit format: type(scope)!: description (! indicates breaking change)
$script:ConventionalCommitRegex = [regex]'^(\w+)(?:\(([^)]*)\))?(!)?:\s*(.*)'

# Pattern for PR references: (#123)
$script:PrReferenceRegex = [regex]'\s*(\(#(\d+)\))$'

# Release preparation entries superseded by linked release history.
$script:LinkedReleaseRegex = [regex]'(?:^|:\s*)(Release [a-zA-Z0-9_-]+ \d+\.\d+\.\d+)\s+\(#\d+\)$'

# Release-maintenance commits must not add themselves to the generated section.
$script:GeneratedReleaseNotesRegex = [regex]'^(?:(?:refresh|finalize|regenerate).*(?:release )?notes|(?:prepare|refresh).*\brelease)(?:\s+\(#\d+\))?$'

# Branch integration history is not a consumer-visible release change.
$script:MergeCommitRegex = [regex]'^Merge\b'

# Pattern for semantic version format: major.minor.patch
$script:SemanticVersionRegex = [regex]'^\d+\.\d+\.\d+$'

# Pattern for extracting version from Cargo.toml: version = "x.y.z"
$script:CargoVersionRegex = [regex]'(?<=version\s*=\s*")[^"]+'

# Pattern for GitHub repository URL matching
$script:GitHubRepoRegex = [regex]'github\.com[/:]([\w.-]+/[\w.-]+)'

# --- HELPER FUNCTIONS ---

function Test-CommandExists {
    param([string]$Command)
    return $null -ne (Get-Command $Command -ErrorAction SilentlyContinue)
}

function Test-ValidCrateName {
    param([string]$crateName)
    # Validate crate name: must contain only letters, numbers, hyphens, and underscores
    # Must not start or end with hyphen, and must not be empty
    return $crateName -match '^[a-zA-Z0-9]([a-zA-Z0-9_-]*[a-zA-Z0-9])?$' -and $crateName.Length -le 64
}

function Test-ValidVersion {
    param([string]$version)
    if ([string]::IsNullOrEmpty($version)) {
        return $true  # Empty version is valid (will be auto-incremented)
    }
    return $script:SemanticVersionRegex.IsMatch($version)
}

function Compare-SemanticVersions {
    param(
        [string]$version1,
        [string]$version2
    )

    # Parse version strings into arrays of integers
    $v1Parts = $version1.Split('.') | ForEach-Object { [int]$_ }
    $v2Parts = $version2.Split('.') | ForEach-Object { [int]$_ }

    # Ensure both arrays have 3 elements (major, minor, patch)
    while ($v1Parts.Count -lt 3) { $v1Parts += 0 }
    while ($v2Parts.Count -lt 3) { $v2Parts += 0 }

    # Compare major, minor, patch in order
    for ($i = 0; $i -lt 3; $i++) {
        if ($v1Parts[$i] -gt $v2Parts[$i]) {
            return 1  # version1 > version2
        }
        elseif ($v1Parts[$i] -lt $v2Parts[$i]) {
            return -1  # version1 < version2
        }
    }

    return 0  # versions are equal
}

# Determines whether a version bump is semver-incompatible, following Cargo's
# semver compatibility rules:
#   - For stable versions (>= 1.0.0): incompatible if the major version changes.
#   - For pre-release versions (0.x.y, x >= 1): incompatible if the minor version changes.
#   - For initial development versions (0.0.x): every change is incompatible.
# Returns $true if the bump is incompatible, $false otherwise.
function Test-SemverIncompatibleBump {
    param(
        [string]$oldVersion,
        [string]$newVersion
    )

    $oldParts = $oldVersion.Split('.') | ForEach-Object { [int]$_ }
    $newParts = $newVersion.Split('.') | ForEach-Object { [int]$_ }

    while ($oldParts.Count -lt 3) { $oldParts += 0 }
    while ($newParts.Count -lt 3) { $newParts += 0 }

    # For versions >= 1.0.0, incompatible if major version changed
    if ($oldParts[0] -ge 1) {
        return $newParts[0] -ne $oldParts[0]
    }

    # For versions 0.x.y where x >= 1, incompatible if minor version changed
    if ($oldParts[1] -ge 1) {
        return $newParts[1] -ne $oldParts[1]
    }

    # For versions 0.0.x, every change is incompatible
    return $newParts[2] -ne $oldParts[2]
}

# Finds published workspace crates that have a direct (non-dev, non-build) dependency
# on the given crate. Uses 'cargo metadata' for reliable JSON-based dependency resolution
# rather than TOML parsing. Returns an array of crate folder names (suitable for passing
# to release-crate.ps1). Unpublished crates (publish = false) are excluded since they
# do not need follow-up releases.
function Get-DirectDependents {
    param(
        [string]$crateName,
        [string]$repoRoot
    )

    $rootManifest = Join-Path $repoRoot "Cargo.toml"
    $metadataJson = $null
    $metadataExitCode = 1
    $previousNativeErrorPreference = $PSNativeCommandUseErrorActionPreference
    try {
        $PSNativeCommandUseErrorActionPreference = $false
        $metadataJson = cargo metadata --format-version=1 --no-deps --manifest-path $rootManifest
        $metadataExitCode = $LASTEXITCODE
    } finally {
        $PSNativeCommandUseErrorActionPreference = $previousNativeErrorPreference
    }
    if ($metadataExitCode -ne 0) {
        Write-Warning "Failed to run 'cargo metadata'. Skipping dependent crate check."
        return @()
    }

    $metadata = $metadataJson | ConvertFrom-Json

    # Normalize crate name for comparison (hyphens and underscores are equivalent in Cargo)
    $normalizedTargetName = $crateName.Replace('-', '_')

    $dependents = @()
    $cratesDir = (Join-Path $repoRoot "crates").Replace('/', '\')

    foreach ($package in $metadata.packages) {
        # Normalize path separators for reliable comparison
        $manifestDir = (Split-Path $package.manifest_path -Parent).Replace('/', '\')

        # Only consider packages within the workspace crates directory
        if (-not $manifestDir.StartsWith($cratesDir, [System.StringComparison]::OrdinalIgnoreCase)) {
            continue
        }

        # Skip the crate itself
        $normalizedPackageName = $package.name.Replace('-', '_')
        if ($normalizedPackageName -eq $normalizedTargetName) {
            continue
        }

        # Skip crates that are not published (publish = [] in cargo metadata means publish = false)
        if ($null -ne $package.publish -and $package.publish.Count -eq 0) {
            continue
        }

        # Check if this package has a direct (non-dev, non-build) dependency on the target crate
        foreach ($dep in $package.dependencies) {
            $normalizedDepName = $dep.name.Replace('-', '_')
            if ($normalizedDepName -eq $normalizedTargetName -and [string]::IsNullOrEmpty($dep.kind)) {
                # Extract folder name from manifest path for use as release-crate.ps1 input
                $folderName = Split-Path $manifestDir -Leaf
                $dependents += $folderName
                break
            }
        }
    }

    return $dependents
}

function Get-CurrentVersion {
    param([string]$cargoTomlPath)

    if (-not (Test-Path $cargoTomlPath)) {
        Write-Error "Could not find Cargo.toml file at '$cargoTomlPath'." -ErrorAction Stop
    }

    $cargoContent = Get-Content $cargoTomlPath -Raw
    $currentVersionMatch = $script:CargoVersionRegex.Match($cargoContent)
    if (-not $currentVersionMatch.Success) {
        Write-Error "Could not determine current version from '$cargoTomlPath'." -ErrorAction Stop
    }

    return $currentVersionMatch.Value
}

function Invoke-GitCommand {
    param(
        [string]$command,
        [string]$errorMessage = "Git command failed"
    )

    $result = @(Invoke-Expression "git $command" 2>&1)
    if ($LASTEXITCODE -ne 0) {
        Write-Error "$errorMessage. Git command: git $command. Error: $result" -ErrorAction Stop
    }

    # Return empty array instead of null for commands with no output
    if ($null -eq $result -or $result.Count -eq 0) {
        return @()
    }

    return $result
}

function Sort-KeysByPreferredOrder {
    param(
        [string[]]$allKeys,
        [string[]]$preferredOrder
    )
    $sortedKeys = [System.Collections.ArrayList]::new()
    $remainingKeys = [System.Collections.ArrayList]::new()
    $remainingKeys.AddRange($allKeys)

    foreach ($key in $preferredOrder) {
        if ($remainingKeys.Contains($key)) {
            $null = $sortedKeys.Add($key)
            $null = $remainingKeys.Remove($key)
        }
    }

    $remainingKeys.Sort()
    $sortedKeys.AddRange($remainingKeys)
    return $sortedKeys
}

function Format-ConventionalCommits {
    param(
        [string[]]$rawCommitMessages,
        [string]$prBaseUrl
    )

    if (-not $rawCommitMessages) {
        return @()
    }

    $groupedCommits = [ordered]@{}
    $linkedReleases = @(
        foreach ($message in $rawCommitMessages) {
            $conventional = $script:ConventionalCommitRegex.Match($message)
            if ($conventional.Success -and $script:IgnoredTypes -contains $conventional.Groups[1].Value) {
                continue
            }
            $linkedRelease = $script:LinkedReleaseRegex.Match($message)
            if ($linkedRelease.Success) {
                $linkedRelease.Groups[1].Value
            }
        }
    )

    foreach ($message in $rawCommitMessages) {
        if ($script:MergeCommitRegex.IsMatch($message)) {
            continue
        }

        $type = "miscellaneous"
        $scope = ""
        $description = $message
        $isConventional = $false

        $conventionalMatch = $script:ConventionalCommitRegex.Match($message)
        $isBreaking = $false
        if ($conventionalMatch.Success) {
            $type = $conventionalMatch.Groups[1].Value
            $scope = $conventionalMatch.Groups[2].Value
            $isBreaking = $conventionalMatch.Groups[3].Value -eq '!'
            $description = $conventionalMatch.Groups[4].Value
            $isConventional = $true
        }

        if ($isConventional -and $script:IgnoredTypes -contains $type) {
            continue
        }

        if (-not $isBreaking -and $type -eq 'chore' -and $script:GeneratedReleaseNotesRegex.IsMatch($description)) {
            continue
        }

        if ($linkedReleases -ccontains $description) {
            continue
        }

        if (-not [string]::IsNullOrWhiteSpace($scope)) {
            $description = "${scope}: $description"
        }

        if (-not [string]::IsNullOrEmpty($prBaseUrl)) {
            $prMatch = $script:PrReferenceRegex.Match($description)
            if ($prMatch.Success) {
                $fullMatch = $prMatch.Groups[0].Value
                $prNumber  = $prMatch.Groups[2].Value
                $prLink    = " ([#$prNumber]($prBaseUrl/$prNumber))"
                $description = $description.Substring(0, $description.Length - $fullMatch.Length) + $prLink
            }
        }

        # Breaking changes are grouped separately, regardless of the commit type
        $groupKey = if ($isBreaking) {
            'breaking'
        } elseif ($script:TypeGroupMapping.ContainsKey($type)) {
            $script:TypeGroupMapping[$type]
        } else {
            $type
        }

        if (-not $groupedCommits.Contains($groupKey)) {
            $groupedCommits[$groupKey] = [System.Collections.ArrayList]::new()
        }

        [void]$groupedCommits[$groupKey].Add("  - $description")
    }

    $sortedKeys = Sort-KeysByPreferredOrder -allKeys $groupedCommits.Keys -preferredOrder $script:TypeOrder
    $formattedLines = @()
    foreach ($type in $sortedKeys) {
        if ($groupedCommits[$type].Count -gt 0) {
            $headerName = if ($script:HeaderNameMapping.ContainsKey($type)) { $script:HeaderNameMapping[$type] } else { $type.Substring(0, 1).ToUpper() + $type.Substring(1) }
            $formattedLines += @("- $headerName", "") + @($groupedCommits[$type]) + @("")
        }
    }

    if ($formattedLines.Count -gt 0 -and [string]::IsNullOrWhiteSpace($formattedLines[-1])) {
        if ($formattedLines.Count -gt 1) {
            $formattedLines = $formattedLines[0..($formattedLines.Count - 2)]
        } else {
            $formattedLines = @()
        }
    }

    return $formattedLines
}

# --- SCRIPT FUNCTIONS ---

function Update-WorkspaceDependencyVersions {
    param([string]$Content, [string]$CrateName, [string]$Version)

    $name = [regex]::Escape($CrateName).Replace('_', '[-_]')
    $crateKey = '(?:' + $name + '|"' + $name + '"|''' + $name + ''')'
    $aliasKey = '(?:[\w-]+|"[^"\r\n]+"|''[^''\r\n]+'')'
    $package = '(?:"' + $name + '"|''' + $name + ''')'
    $packageKey = '(?:package|"package"|''package'')'
    $versionKey = '(?:version|"version"|''version'')'
    $quotedString = '(?:"(?:\\.|[^"\\])*"|''[^'']*'')'
    $fieldPrefix = '(?:\s*|(?:' + $quotedString + '|[^"''{}])*?,\s*)'
    $entry = '(?:' + $crateKey + '\s*=\s*\{(?!' + $fieldPrefix + $packageKey + '\s*=)|' + $aliasKey + '\s*=\s*\{(?=' + $fieldPrefix + $packageKey + '\s*=\s*' + $package + '))'
    $pattern = '(?m)^([ \t]*' + $entry + $fieldPrefix + $versionKey + '\s*=\s*["''])(?<pin>=?)[^"'']+'
    $tablePattern = '(?ms)(^[ \t]*\[[ \t]*(?:workspace|"workspace"|''workspace'')[ \t]*\.[ \t]*(?:dependencies|"dependencies"|''dependencies'')[ \t]*\][^\r\n]*\r?\n)(.*?)(?=^[ \t]*\[|\z)'
    [regex]::Replace($Content, $tablePattern, {
        param($table)
        $table.Groups[1].Value + [regex]::Replace($table.Groups[2].Value, $pattern, {
            param($match)
            $match.Groups[1].Value + $match.Groups['pin'].Value + $Version
        })
    })
}

function Update-CrateVersion {
    param(
        [string]$crateName,
        [string]$version,
        [string]$bump,
        [string]$crateCargoToml,
        [string]$rootCargoToml
    )

    $currentVersion = Get-CurrentVersion -cargoTomlPath $crateCargoToml

    $newVersion = ""
    if ([string]::IsNullOrEmpty($version)) {
        $versionParts = $currentVersion.Split('.')
        # Ensure versionParts has 3 elements (major, minor, patch)
        while ($versionParts.Count -lt 3) {
            $versionParts += '0'
        }

        # Determine which version component to bump
        $bumpType = if ([string]::IsNullOrEmpty($bump)) { 'minor' } else { $bump }

        switch ($bumpType) {
            'major' {
                $versionParts[0] = [int]$versionParts[0] + 1
                $versionParts[1] = '0'
                $versionParts[2] = '0'
            }
            'minor' {
                $versionParts[1] = [int]$versionParts[1] + 1
                $versionParts[2] = '0'
            }
            'patch' {
                $versionParts[2] = [int]$versionParts[2] + 1
            }
        }

        $newVersion = $versionParts -join '.'
        Write-Host "✅ Incrementing $bumpType version from $currentVersion to $newVersion."
    }
    else {
        $newVersion = $version
        Write-Host "✅ Using specified version: $newVersion."
    }

    Write-Host "📝 Updating '$crateCargoToml'..."
    (Get-Content $crateCargoToml -Raw) -replace '(?<=version\s*=\s*")[^"]+', $newVersion | Set-Content $crateCargoToml -NoNewline

    Write-Host "📝 Updating '$rootCargoToml'..."

    Update-WorkspaceDependencyVersions -Content (Get-Content $rootCargoToml -Raw) -CrateName $crateName -Version $newVersion |
        Set-Content $rootCargoToml -NoNewline

    cargo check -p $crateName --quiet | Write-Host
    if ($LASTEXITCODE -ne 0) {
        Write-Error "Cargo check failed after version update. Please verify the changes." -ErrorAction Stop
    }

    return $newVersion
}

function Write-BackfilledChangelogVersion {
    param(
        [string]$crateName,
        [string]$version,
        [string]$crateFolder,
        [string]$changelogFile,
        [string]$prBaseUrl
    )

    $tags = @(
        Invoke-GitCommand -Command "tag --list `"$crateName-v*`"" -ErrorMessage "Failed to retrieve git tags"
    )
    $releaseTags = @(
        $tags |
            Where-Object { $_ -match "^${crateName}-v\d+\.\d+\.\d+$" } |
            Sort-Object { [version]($_ -replace "^${crateName}-v", '') }
    )

    $targetTag = "$crateName-v$version"
    $targetIndex = [array]::IndexOf($releaseTags, $targetTag)
    if ($targetIndex -lt 0) {
        Write-Error "Cannot backfill version '$version': tag '$targetTag' does not exist." -ErrorAction Stop
    }

    $previousTag = if ($targetIndex -gt 0) { $releaseTags[$targetIndex - 1] } else { $null }
    $range = if ($previousTag) { "$previousTag..$targetTag" } else { $targetTag }
    $rawCommits = @(
        Invoke-GitCommand -Command "log $range --pretty=format:`"%s`" -- `"$crateFolder`"" -ErrorMessage "Failed to retrieve git log for '$range'"
    )
    $formattedCommits = Format-ConventionalCommits -rawCommitMessages $rawCommits -prBaseUrl $prBaseUrl
    if (-not $formattedCommits) {
        Write-Error "No relevant commits found for '$range'." -ErrorAction Stop
    }

    $releaseCommit = Invoke-GitCommand -Command "rev-list -n 1 $targetTag" -ErrorMessage "Failed to resolve release commit for '$targetTag'"
    $releaseDate = Invoke-GitCommand -Command "show -s --format=`"%cs`" $releaseCommit" -ErrorMessage "Failed to retrieve release date for '$targetTag'"
    $newVersionSection = @("## [$version] - $releaseDate", "")
    $newVersionSection += $formattedCommits
    $newVersionSection += ""
    $sectionText = ($newVersionSection -join "`n") + "`n"

    $existingContent = if (Test-Path $changelogFile) {
        Get-Content $changelogFile -Raw
    } else {
        "# Changelog`n"
    }

    $escapedVersion = [regex]::Escape($version)
    $targetSectionPattern = "(?ms)^## \[$escapedVersion\].*?(?=^## \[|\z)"
    $existingContent = [regex]::Replace($existingContent, $targetSectionPattern, '').TrimEnd() + "`n"

    $insertPosition = $existingContent.Length
    $versionMatches = [regex]::Matches($existingContent, '(?m)^## \[(\d+\.\d+\.\d+)\]')
    foreach ($versionMatch in $versionMatches) {
        if ([version]$versionMatch.Groups[1].Value -lt [version]$version) {
            $insertPosition = $versionMatch.Index
            break
        }
    }

    $newContent = if ($insertPosition -eq $existingContent.Length) {
        $existingContent.TrimEnd() + "`n`n" + $sectionText
    } else {
        $existingContent.Insert($insertPosition, $sectionText)
    }

    ($newContent.TrimEnd() + "`n") | Set-Content $changelogFile -NoNewline
    Write-Host "✅ Changelog version '$version' reconstructed from '$range'."
}

function Write-Changelog {
    param(
        [string]$crateName,
        [string]$oldVersion,
        [string]$newVersion,
        [string]$crateFolder,
        [string]$changelogFile,
        [string]$prBaseUrl
    )

    $tags = @(
        Invoke-GitCommand -Command "tag --list `"$crateName-v*`"" -ErrorMessage "Failed to retrieve git tags"
    )
    $latestTag = $null
    $initialCommit = $null
    $previousReleaseCommit = $null
    if ($null -eq $tags -or $tags.Count -eq 0) {
        Write-Warning "No tags found for crate '$crateName'. Generating changelog from the available repository history."
    } else {
        $filteredTags = @($tags | Where-Object { $_ -match "^${crateName}-v\d+\.\d+\.\d+$" })
        if ($filteredTags.Count -gt 0) {
            $sortedTags = @($filteredTags | Sort-Object { [version]($_ -replace "${crateName}-v", '') })
            $latestTag = $sortedTags[-1]
            $previousReleaseCommit = Invoke-GitCommand -Command "rev-list -n 1 $latestTag" -ErrorMessage "Failed to resolve latest release tag"
        } else {
            Write-Warning "No valid semantic version tags found for crate '$crateName'. Generating changelog from the available repository history."
        }
    }

    $currentDate = (Get-Date).ToString('yyyy-MM-dd')

    # Get commits since the latest tag (unreleased commits)
    if (-not $latestTag) {
        $crateCommits = @(Invoke-GitCommand -Command "log --reverse --format=`"%H`" -- `"$crateFolder`"" -ErrorMessage "Failed to retrieve crate history")
        if ($crateCommits.Count -gt 0) {
            $initialCommit = $crateCommits[0]
            $previousReleaseCommit = $initialCommit
        }
    }

    # A newly introduced crate may have shipped before its first release tag was created. Its
    # introduction belongs to that initial version, not to the next release generated from HEAD.
    $hasEarlierReleaseSection = $false
    if (Test-Path $changelogFile) {
        $existingVersions = [regex]::Matches((Get-Content $changelogFile -Raw), '(?m)^## \[(\d+\.\d+\.\d+)\]')
        $hasEarlierReleaseSection = $null -ne (
            $existingVersions |
                Where-Object { [version]$_.Groups[1].Value -lt [version]$newVersion } |
                Select-Object -First 1
        )
    }

    $range = if ($latestTag) {
        "$latestTag..HEAD"
    } elseif ($initialCommit -and
              $oldVersion -ne "0.0.0" -and
              ($oldVersion -ne $newVersion -or $hasEarlierReleaseSection)) {
        "$initialCommit..HEAD"
    } else {
        "HEAD"
    }
    $rawCommits = @(
        Invoke-GitCommand -Command "log $range --pretty=format:`"%s`" -- `"$crateFolder`"" -ErrorMessage "Failed to retrieve git log for unreleased commits"
    )
    if ($null -eq $rawCommits -or $rawCommits.Count -eq 0) {
        $rawCommits = @()
    }

    if (-not $rawCommits) {
        Write-Warning "No unreleased commits found to add to the changelog."
        return
    }

    $formattedCommits = Format-ConventionalCommits -rawCommitMessages $rawCommits -prBaseUrl $prBaseUrl
    if (-not $formattedCommits) {
        Write-Warning "No relevant commits found to add to the changelog (all commits may be filtered out)."
        return
    }

    # Build the new version section
    $newVersionSection = @("## [$newVersion] - $currentDate", "")
    $newVersionSection += $formattedCommits
    $newVersionSection += ""

    # Check if changelog file exists and has content
    if (Test-Path $changelogFile) {
        $existingContent = Get-Content $changelogFile -Raw
        if ($existingContent) {
            # Rerunning a release replaces that version's generated section rather than duplicating
            # it. This also repairs output produced before initial-release history was separated.
            $escapedNewVersion = [regex]::Escape($newVersion)
            $targetSectionPattern = "(?ms)^## \[$escapedNewVersion\].*?(?=^## \[|\z)"
            $existingContent = [regex]::Replace($existingContent, $targetSectionPattern, '').TrimEnd() + "`n"
            $existingContent = [regex]::Replace($existingContent, '(?m)^# Changelog\s*\r?\n(?=## \[)', "# Changelog`n`n")

            $initialReleasePattern = '(?s)## \[Unreleased\]\s*-\s*Initial release\.\s*\z'
            $wasInitialRelease = $existingContent -match $initialReleasePattern

            if ($oldVersion -ne $newVersion -and $wasInitialRelease -and $previousReleaseCommit) {
                $initialDate = Invoke-GitCommand -Command "show -s --format=`"%cs`" $previousReleaseCommit" -ErrorMessage "Failed to retrieve initial release date"
                $initialSection = "## [$oldVersion] - $initialDate`n`n- Initial release.`n"
                $existingContent = [regex]::Replace($existingContent, $initialReleasePattern, $initialSection)
            }

            $escapedOldVersion = [regex]::Escape($oldVersion)
            $hasInitialVersion = $existingContent -match "(?m)^## \[$escapedOldVersion\]"
            $hasReleasedVersion = $existingContent -match '(?m)^## \[\d+\.\d+\.\d+\]'
            # A gap in an established changelog does not mean the previous version was the initial release.
            if ($oldVersion -ne $newVersion -and
                $oldVersion -ne "0.0.0" -and
                -not $hasInitialVersion -and
                -not $hasReleasedVersion -and
                $previousReleaseCommit) {
                $initialDate = Invoke-GitCommand -Command "show -s --format=`"%cs`" $previousReleaseCommit" -ErrorMessage "Failed to retrieve initial release date"
                $existingContent = $existingContent.TrimEnd() + "`n`n## [$oldVersion] - $initialDate`n`n- Initial release.`n"
            }

            # Keep the explanatory preamble directly below the title and `Unreleased` first.
            $unreleasedMatch = [regex]::Match($existingContent, '(?m)^## \[Unreleased\]\s*\r?\n(?:\r?\n)*')
            $sectionMatch = [regex]::Match($existingContent, '(?m)^## \[')
            if (-not $unreleasedMatch.Success) {
                $insertPosition = if ($sectionMatch.Success) { $sectionMatch.Index } else { $existingContent.Length }
                $separator = if ($insertPosition -eq $existingContent.Length) { "`n" } else { "" }
                $existingContent = $existingContent.Substring(0, $insertPosition) +
                                   $separator + "## [Unreleased]`n`n" +
                                   $existingContent.Substring($insertPosition)
                $unreleasedMatch = [regex]::Match($existingContent, '(?m)^## \[Unreleased\]\s*\r?\n(?:\r?\n)*')
            }

            if ($unreleasedMatch.Success) {
                $insertPosition = $unreleasedMatch.Index + $unreleasedMatch.Length
                $newContent = $existingContent.Substring(0, $insertPosition) +
                              ($newVersionSection -join "`n") + "`n" +
                              $existingContent.Substring($insertPosition)
                $newContent | Set-Content $changelogFile -NoNewline
                Write-Host "✅ Changelog updated at '$changelogFile'."
                return
            }
        }
    }

    # If no existing changelog or couldn't parse it, create a new one
    $changelogContent = @("# Changelog", "")
    $changelogContent += $newVersionSection
    $changelogContent | Out-File -FilePath $changelogFile -Encoding utf8
    Write-Host "✅ Changelog created at '$changelogFile'."
}

function Update-Readme {
    param(
        [string]$crateName,
        [string]$crateFolder
    )

    $readmeTemplate = Join-Path $crateFolder "../README.j2"
    if (-not (Test-Path $readmeTemplate)) {
        Write-Warning "README template not found at '$readmeTemplate'. Skipping README generation."
        return
    }

    if (-not (Test-CommandExists -command "cargo-doc2readme")) {
        Write-Warning "cargo-doc2readme is not installed. Skipping README generation. Install with: cargo install cargo-doc2readme"
        return
    }

    Write-Host "📝 Updating README.md..."
    Push-Location $crateFolder
    try {
        $previousNativeErrorPreference = $PSNativeCommandUseErrorActionPreference
        try {
            $PSNativeCommandUseErrorActionPreference = $false
            $result = cargo doc2readme --lib --template ../README.j2 2>&1
            $readmeExitCode = $LASTEXITCODE
        } finally {
            $PSNativeCommandUseErrorActionPreference = $previousNativeErrorPreference
        }
        if ($readmeExitCode -ne 0) {
            Write-Warning "Failed to generate README: $result"
        } else {
            Write-Host "✅ README.md updated."
        }
    }
    finally {
        Pop-Location
    }
}

# Displays a warning when a semver-incompatible release has been prepared and other
# published workspace crates depend on the released crate. These dependents will need
# their own releases to reference the new version. The user must decide for each
# dependent whether the change is breaking in that crate's context and run
# release-crate.ps1 accordingly.
function Show-DependentCratesWarning {
    param(
        [string]$crateName,
        [string]$oldVersion,
        [string]$newVersion,
        [string[]]$dependentCrates
    )

    Write-Host ""
    Write-Host "⚠️  SEMVER-INCOMPATIBLE RELEASE DETECTED" -ForegroundColor Yellow
    Write-Host "The version bump from $oldVersion to $newVersion is semver-incompatible." -ForegroundColor Yellow
    Write-Host ""
    Write-Host "The following workspace crates have a direct dependency on '$crateName'" -ForegroundColor Yellow
    Write-Host "and will also need to be released to reference the new version:" -ForegroundColor Yellow
    Write-Host ""
    foreach ($dependent in $dependentCrates) {
        Write-Host "  - $dependent" -ForegroundColor Yellow
    }
    Write-Host ""
    Write-Host "For each dependent crate, decide whether this is a breaking or non-breaking" -ForegroundColor Yellow
    Write-Host "change in that crate's context, then run:" -ForegroundColor Yellow
    Write-Host ""
    foreach ($dependent in $dependentCrates) {
        Write-Host "  .\scripts\release-crate.ps1 $dependent -Bump <major|minor|patch>" -ForegroundColor DarkGray
    }
    Write-Host ""
}

function Show-FinalMessage {
    param(
        [string]$crateName,
        [string]$newVersion
    )

    Write-Host "---" -ForegroundColor Green
    Write-Host "🎉 Success! Next steps:" -ForegroundColor Green
    Write-Host "1. Review the changes in the updated files." -ForegroundColor Green
    Write-Host "2. Commit the changes and push the changes:" -ForegroundColor Green
    Write-Host "   git add ." -ForegroundColor DarkGray
    Write-Host "   git commit -m `"feat($crateName): release v$newVersion`"" -ForegroundColor DarkGray
    Write-Host "   git push origin mybranch" -ForegroundColor DarkGray
    Write-Host "3. Once the commit is merged to main, automation will tag the commit and release to crates.io" -ForegroundColor Green
    Write-Host "---" -ForegroundColor Green
}

# --- SCRIPT EXECUTION ---

# 1. INPUT VALIDATION
if (-not (Test-ValidCrateName -crateName $CrateName)) {
    Write-Error "Invalid crate name '$CrateName'. Crate names must contain only letters, numbers, hyphens, and underscores, cannot start or end with hyphen, and must be 64 characters or less."
    Exit 1
}

if (-not [string]::IsNullOrEmpty($Version) -and -not [string]::IsNullOrEmpty($Bump)) {
    Write-Error "The -Version and -Bump options are mutually exclusive. Please specify only one."
    Exit 1
}

if (-not [string]::IsNullOrEmpty($BackfillVersion) -and
    (-not [string]::IsNullOrEmpty($Version) -or -not [string]::IsNullOrEmpty($Bump))) {
    Write-Error "The -BackfillVersion option is mutually exclusive with -Version and -Bump."
    Exit 1
}

if (-not (Test-ValidVersion -version $Version)) {
    Write-Error "Invalid version format '$Version'. Version must follow semantic versioning format (e.g., '1.2.3')."
    Exit 1
}

if (-not (Test-ValidVersion -version $BackfillVersion)) {
    Write-Error "Invalid backfill version format '$BackfillVersion'. Version must follow semantic versioning format (e.g., '1.2.3')."
    Exit 1
}

# 2. PRE-FLIGHT CHECKS
if (-not (Test-CommandExists -command "git")) {
    Write-Error "Git is not installed or not found in your PATH."
    Exit 1
}

$repoRoot = Get-Location
if (-not (Test-Path (Join-Path $repoRoot ".git"))) {
    Write-Error "This script must be run from the root of a Git repository."
    Exit 1
}

$crateFolder = Join-Path $repoRoot "crates/$CrateName"
if (-not (Test-Path $crateFolder)) {
    Write-Error "Crate folder not found at '$crateFolder'. Please check the CrateName."
    Exit 1
}

# 3. DETERMINE GITHUB REPO URL
$prBaseUrl = $null
$remoteUrl = Invoke-GitCommand -command "remote get-url origin" -errorMessage "Failed to get remote URL"
if ($remoteUrl -and $remoteUrl -match $script:GitHubRepoRegex) {
    $repoIdentifier = $matches[1] -replace '\.git$', ''
    $prBaseUrl = "https://github.com/$repoIdentifier/pull"
} else {
    Write-Warning "Could not determine GitHub repository from remote 'origin'. Links will not be generated."
}

# 4. DEFINE FILE PATHS
$crateCargoToml = Join-Path $crateFolder "Cargo.toml"
$rootCargoToml = Join-Path $repoRoot "Cargo.toml"
$changelogFile = Join-Path $crateFolder "CHANGELOG.md"

if ((-not (Test-Path $crateCargoToml)) -or (-not (Test-Path $rootCargoToml))) {
    Write-Error "Could not find Cargo.toml file in the crate folder or repository root."
    Exit 1
}

# 5. VERSION COMPARISON VALIDATION
if (-not [string]::IsNullOrEmpty($Version)) {
    $currentVersion = Get-CurrentVersion -cargoTomlPath $crateCargoToml
    if ($null -eq $currentVersion) {
        Write-Error "Failed to get current version for comparison. Aborting."
        Exit 1
    }

    $versionComparison = Compare-SemanticVersions -version1 $Version -version2 $currentVersion
    if ($versionComparison -lt 0) {
        Write-Error "Specified version '$Version' cannot be lower than current version '$currentVersion'."
        Exit 1
    }
    if ($versionComparison -eq 0) {
        $releaseTag = "$CrateName-v$Version"
        $existingTag = Invoke-GitCommand -command "tag --list `"$releaseTag`"" -errorMessage "Failed to inspect release tags"
        if ($existingTag) {
            Write-Error "Version '$Version' is already tagged as '$releaseTag'. Use -BackfillVersion to regenerate published notes."
            Exit 1
        }
    }
}

# 6. EXECUTE WORKFLOW
try {
    if (-not [string]::IsNullOrEmpty($BackfillVersion)) {
        Write-BackfilledChangelogVersion -crateName $CrateName -version $BackfillVersion -crateFolder $crateFolder -changelogFile $changelogFile -prBaseUrl $prBaseUrl
    } else {
        $oldVersion = Get-CurrentVersion -cargoTomlPath $crateCargoToml

        $newVersion = Update-CrateVersion -crateName $CrateName -version $Version -bump $Bump -crateCargoToml $crateCargoToml -rootCargoToml $rootCargoToml
        if ($null -eq $newVersion) {
            Write-Error "Failed to update crate version. Aborting."
            Exit 1
        }

        Write-Changelog -crateName $CrateName -oldVersion $oldVersion -newVersion $newVersion -crateFolder $crateFolder -changelogFile $changelogFile -prBaseUrl $prBaseUrl
        Update-Readme -crateName $CrateName -crateFolder $crateFolder

        if (Test-SemverIncompatibleBump -oldVersion $oldVersion -newVersion $newVersion) {
            $dependentCrates = Get-DirectDependents -crateName $CrateName -repoRoot $repoRoot
            if (@($dependentCrates).Count -gt 0) {
                Show-DependentCratesWarning -crateName $CrateName -oldVersion $oldVersion -newVersion $newVersion -dependentCrates $dependentCrates
            }
        }

        Show-FinalMessage -crateName $CrateName -newVersion $newVersion
    }
}
catch {
    Write-Error "Script failed: $_"
    Exit 1
}
