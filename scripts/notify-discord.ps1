[CmdletBinding()]
param(
    [string]$InstallerPath,
    [string]$Changelog
)

$ErrorActionPreference = 'Stop'

if (-not $env:DISCORD_WEBHOOK_URL) { throw 'Missing DISCORD_WEBHOOK_URL repository secret' }
if (-not $env:GITHUB_REPOSITORY -or -not $env:GITHUB_REF_NAME) { throw 'Missing release repository or tag' }

# 1. Resolve changelog
if (-not $Changelog) {
    if ($env:RELEASE_CHANGELOG) {
        $Changelog = $env:RELEASE_CHANGELOG
    } elseif ($env:RELEASE_NOTES) {
        $Changelog = $env:RELEASE_NOTES
    }
}

if (-not $Changelog) {
    try {
        if (Get-Command gh -ErrorAction SilentlyContinue) {
            $body = (& gh release view $env:GITHUB_REF_NAME --repo $env:GITHUB_REPOSITORY --json body -q .body 2>$null)
            if ($LASTEXITCODE -eq 0 -and $body) {
                if ($body -is [array]) {
                    $Changelog = ($body -join "`n").Trim()
                } else {
                    $Changelog = ([string]$body).Trim()
                }
            }
        }
    } catch {}
}

# No guessing from git history: a merge commit subject is not a changelog.
if (-not $Changelog -or -not $Changelog.Trim()) {
    throw 'Missing release notes. Add a CHANGELOG.md section for this version; nothing was posted to Discord.'
}

# Clean changelog: strip redundant markdown headers and trailing installer notes
$cleanChangelog = $Changelog -replace '(?im)^##\s*What''s\s*(?:New|Changed)[^\r\n]*\r?\n+', ''
$cleanChangelog = $cleanChangelog -replace '(?im)\r?\n\r?\n(?:The\s+Windows\s+installer|The\s+installer)[^\r\n]*\z', ''
$cleanChangelog = $cleanChangelog.Trim()
if (-not $cleanChangelog) { $cleanChangelog = $Changelog }

# Normalize bullet points to markdown list items
$cleanChangelog = $cleanChangelog -replace '(?m)^[•*]\s*', '- '

$commitStyle = '(?im)^(?:- )?(?:Merge (?:pull request|branch)\b|(?:feat|fix|chore|ci|docs|test|refactor|perf|build|style)(?:\([^)]*\))?!?:)'
if ($cleanChangelog -match $commitStyle) {
    throw 'Release notes look like commit messages. Write user-facing bullets in CHANGELOG.md; nothing was posted to Discord.'
}

# Discord embed fields hold 1024 characters. Keep whole bullets and link the full notes.
$releaseUrl = "https://github.com/$env:GITHUB_REPOSITORY/releases/tag/$([Uri]::EscapeDataString($env:GITHUB_REF_NAME))"
if ($cleanChangelog.Length -gt 1024) {
    $more = "- [Full release notes]($releaseUrl)"
    $budget = 1024 - $more.Length - 1
    $kept = [System.Collections.Generic.List[string]]::new()
    $used = 0
    foreach ($bullet in [regex]::Split($cleanChangelog, '\r?\n(?=- )')) {
        $cost = $bullet.Length + $(if ($kept.Count) { 1 } else { 0 })
        if ($used + $cost -gt $budget) { break }
        $kept.Add($bullet)
        $used += $cost
    }
    if ($kept.Count -eq 0) { $kept.Add($cleanChangelog.Substring(0, $budget - 3).TrimEnd() + '...') }
    $cleanChangelog = ($kept -join "`n") + "`n" + $more
}

# 2. Resolve installer path or download URL
$downloadUrl = "https://github.com/$env:GITHUB_REPOSITORY/releases/download/$([Uri]::EscapeDataString($env:GITHUB_REF_NAME))/Everglow-Desktop-Setup.exe"
$installerName = "Everglow-Desktop-Setup.exe"

$hasFile = $false
$fileDisplay = "[$installerName]($downloadUrl)"

if ($InstallerPath -and (Test-Path $InstallerPath)) {
    $fileItem = Get-Item -Path $InstallerPath
    if ($fileItem.Length -le 25MB) {
        $hasFile = $true
        $installerName = $fileItem.Name
        $sizeMb = [math]::Round($fileItem.Length / 1MB, 2)
        $fileDisplay = "$installerName ($sizeMb MB)"
    }
}

# 3. Build Embed
$tick = [char]96
$fields = [System.Collections.Generic.List[object]]::new()

$fields.Add(@{
    name   = "Version"
    value  = "$tick$env:GITHUB_REF_NAME$tick"
    inline = $true
})

$fields.Add(@{
    name   = "Configuration"
    value  = "$tick" + "Release x64$tick"
    inline = $true
})

$fields.Add(@{
    name   = if ($hasFile) { "Attached File" } else { "Windows Installer" }
    value  = if ($hasFile) { "$tick$fileDisplay$tick" } else { $fileDisplay }
    inline = $true
})

$fields.Add(@{
    name   = "What's New"
    value  = $cleanChangelog
    inline = $false
})

$desc = if ($hasFile) {
    "Download and run the attached executable below."
} else {
    "Download and run the Windows installer below."
}

$mainContent = if ($hasFile) {
    "New Release: **Everglow Desktop $env:GITHUB_REF_NAME** is now available! Download the attached $installerName below."
} else {
    "New Release: **Everglow Desktop $env:GITHUB_REF_NAME** is now available! Download the Windows installer below."
}

$embed = @{
    title       = "Release: Everglow Desktop $env:GITHUB_REF_NAME"
    description = $desc
    color       = 4363994
    fields      = $fields
    footer      = @{ text = "Everglow Desktop Automated Release System" }
    timestamp   = [DateTime]::UtcNow.ToString("yyyy-MM-ddTHH:mm:ssZ")
}

$payloadObj = @{
    username         = "Everglow Desktop Release Bot"
    content          = $mainContent
    embeds           = @($embed)
    allowed_mentions = @{ parse = @() }
}
$jsonString = $payloadObj | ConvertTo-Json -Depth 6 -Compress

$separator = if ($env:DISCORD_WEBHOOK_URL.Contains('?')) { '&' } else { '?' }

function Invoke-DiscordPost {
    # One POST attempt. Throws on failure; the caller decides whether to retry.
    # Failures are normalized to "HTTP {code}: {reason}" (or a bare network
    # message) so the retry classifier works across PowerShell 5.1 WebException,
    # PowerShell 7 HttpResponseException/HttpRequestException, and HttpClient (D2).
    # Timeouts are set on the clients so a hung endpoint fails fast into the
    # retry loop instead of hanging the release job.
    if ($hasFile) {
        Add-Type -AssemblyName System.Net.Http
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        $client = [System.Net.Http.HttpClient]::new()
        $client.Timeout = [TimeSpan]::FromSeconds(120)
        $multipart = [System.Net.Http.MultipartFormDataContent]::new()
        $jsonContent = [System.Net.Http.StringContent]::new($jsonString, [System.Text.Encoding]::UTF8, "application/json")
        $multipart.Add($jsonContent, "payload_json")
        $fileBytes = [System.IO.File]::ReadAllBytes($InstallerPath)
        $fileContent = [System.Net.Http.ByteArrayContent]::new($fileBytes)
        $fileContent.Headers.ContentType = [System.Net.Http.Headers.MediaTypeHeaderValue]::Parse("application/octet-stream")
        $multipart.Add($fileContent, "files[0]", $installerName)
        try {
            $response = $client.PostAsync("$env:DISCORD_WEBHOOK_URL${separator}wait=true", $multipart).GetAwaiter().GetResult()
            if (-not $response.IsSuccessStatusCode) {
                $statusCode = [int]$response.StatusCode
                $retryAfter = $null
                if ($statusCode -eq 429 -and $response.Headers.TryGetValues('Retry-After', [ref]$retryAfter)) {
                    # Clamp at parse (audit M-1 + review D4): parse via
                    # TryParse to a long — `[int]` throws on >int32 digit
                    # strings and HTTP-date values, and a throw here is
                    # classified non-transient below, aborting without
                    # retry. Unparseable/non-positive values fall back to
                    # exponential backoff (no header captured).
                    $parsedRetryAfter = 0L
                    if ([long]::TryParse([string](@($retryAfter)[0]), [ref]$parsedRetryAfter) -and $parsedRetryAfter -gt 0) {
                        $script:discordRetryAfterSeconds = [math]::Min($parsedRetryAfter, 60)
                    }
                }
                throw "HTTP $statusCode`: $($response.ReasonPhrase)"
            }
        } finally {
            $multipart.Dispose()
            $client.Dispose()
        }
    } else {
        try {
            Invoke-RestMethod -Uri "$env:DISCORD_WEBHOOK_URL${separator}wait=true" -Method Post -ContentType 'application/json' -TimeoutSec 120 -Body ([Text.Encoding]::UTF8.GetBytes($jsonString)) | Out-Null
        } catch {
            $response = $_.Exception.Response
            if ($response -and $response.StatusCode) {
                $code = [int]$response.StatusCode
                if ($code -eq 429) {
                    # Type-agnostic header read (D2 step-back): PS 7's
                    # HttpResponseHeaders has TryGetValues, PS 5.1's
                    # WebHeaderCollection does not (the call throws), and
                    # GetValues throws on a missing header on both. Treat any
                    # read failure as "no header" and fall back to backoff.
                    try {
                        $retryAfterValues = $null
                        $hasRetryAfter = $false
                        if ($response.Headers.PSObject.Methods['TryGetValues']) {
                            $hasRetryAfter = $response.Headers.TryGetValues('Retry-After', [ref]$retryAfterValues)
                        } else {
                            $retryAfterValues = @($response.Headers['Retry-After'])
                            # A PSObject-wrapped collection (test double) may not
                            # expose the CLR indexer through ETS; try the property.
                            if ($retryAfterValues.Count -eq 0 -or $null -eq $retryAfterValues[0]) {
                                $prop = $response.Headers.PSObject.Properties['Retry-After']
                                if ($prop) { $retryAfterValues = @($prop.Value) }
                            }
                            $hasRetryAfter = $retryAfterValues.Count -gt 0 -and $null -ne $retryAfterValues[0] -and '' -ne [string]$retryAfterValues[0]
                        }
                        if ($hasRetryAfter) {
                            $retryAfter = @($retryAfterValues) -join ','
                            if ($retryAfter -match '^\d+$') {
                                # Review N1: `[int]` throws on >int32 digit
                                # strings (caught above -> header ignored,
                                # backoff only). TryParse-to-long + clamp
                                # honors the delay like the HttpClient path.
                                $parsedRetryAfter = 0L
                                if ([long]::TryParse($retryAfter, [ref]$parsedRetryAfter) -and $parsedRetryAfter -gt 0) {
                                    $script:discordRetryAfterSeconds = [math]::Min($parsedRetryAfter, 60)
                                }
                            }
                        }
                    } catch {}
                }
                throw "HTTP $code`: $($_.Exception.Message)"
            }
            throw
        }
    }
}

# A transient 429/5xx or network blip must not lose the announcement for an
# already-published release (R8). Retry up to 3 attempts; honor Retry-After on
# 429, exponential backoff otherwise. A duplicate on a lost-response retry is
# preferable to a missing announcement.
$maxAttempts = 3
$lastError = $null
for ($attempt = 1; $attempt -le $maxAttempts; $attempt++) {
    try {
        Invoke-DiscordPost
        $lastError = $null
        break
    } catch {
        $lastError = $_
        $message = $_.Exception.Message
        # Normalized "HTTP {code}:" messages classify directly; a response-less
        # network exception (WebException, or HttpRequestException per D2) is
        # transient by definition. Type check by name so PS 5.1 (no HttpClient
        # types loaded on this path) never fails resolving the type. Walk the
        # InnerException chain: GetAwaiter().GetResult() wraps the real fault in
        # a MethodInvocationException whose inner is the HttpRequestException (D2).
        $isTransient = $message -match '^HTTP (429|5\d\d)\b' -or $message -match 'timed out|timeout'
        if (-not $isTransient) {
            $chain = $_.Exception
            while ($chain -and -not $isTransient) {
                $isTransient = $chain -is [System.Net.WebException] -or $chain.GetType().FullName -in @('System.Net.Http.HttpRequestException', 'Microsoft.PowerShell.Commands.HttpResponseException')
                $chain = $chain.InnerException
            }
        }
        if (-not $isTransient -or $attempt -eq $maxAttempts) { break }
        # Belt-and-braces clamp at the sleep site too (audit M-1).
        $delay = if ($message -match '^HTTP 429\b' -and $script:discordRetryAfterSeconds) { [math]::Min([int]$script:discordRetryAfterSeconds, 60) } elseif ($message -match '^HTTP (429|5\d\d)\b') { [math]::Pow(2, $attempt - 1) } else { [math]::Pow(2, $attempt - 1) }
        $script:discordRetryAfterSeconds = $null
        Start-Sleep -Seconds $delay
    }
}

if ($lastError) {
    # Keep the cause for retries, but never echo the webhook URL back into the log.
    $detail = $lastError.Exception.Message -replace [regex]::Escape($env:DISCORD_WEBHOOK_URL), '<webhook>'
    throw "Discord notification failed. Detail: $detail. The release is already published; check the webhook secret before retrying."
}
