param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]] $Packages
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$prefix = if ($env:HCOM_MOCK_TOOLS_PREFIX) {
    $env:HCOM_MOCK_TOOLS_PREFIX
} else {
    Join-Path $root "target/mock-tools"
}
$cache = if ($env:HCOM_MOCK_TOOLS_NPM_CACHE) {
    $env:HCOM_MOCK_TOOLS_NPM_CACHE
} else {
    Join-Path $root "target/npm-cache"
}

# Pinned `<package>@<version>` specs; comments and blank lines skipped.
$pins = @(Get-Content (Join-Path $PSScriptRoot "mock-tools.pins") |
    ForEach-Object { $_.Trim() } |
    Where-Object { $_ -and -not $_.StartsWith("#") })

function Get-Pin([string] $package) {
    $pin = $pins | Where-Object { $_.StartsWith("$package@") } | Select-Object -First 1
    if (-not $pin) { throw "no pin for $package in scripts/mock-tools.pins" }
    $pin
}

# No args installs every pin. An arg is a tool name (`codex`, `claude`) that
# resolves to its pin, or an explicit npm spec used as given.
$Packages = if (-not $Packages -or $Packages.Count -eq 0) {
    $pins
} else {
    @($Packages | ForEach-Object {
        switch ($_) {
            "codex" { Get-Pin "@openai/codex" }
            { $_ -in "claude", "@anthropic-ai/claude-code" } { Get-Pin "@anthropic-ai/claude-code" }
            default { $_ }
        }
    })
}

New-Item -ItemType Directory -Force $prefix, $cache | Out-Null

# Resolve a tool launcher exactly as Windows does — extension-major within the
# directory, `.EXE` before `.CMD` — so this script, hcom's `which_bin`, and the
# tests' pin check can never disagree about which file they mean.
function Resolve-Launcher([string] $tool) {
    @(".com", ".exe", ".bat", ".cmd", "") |
        ForEach-Object { Join-Path $prefix "$tool$_" } |
        Where-Object { Test-Path -PathType Leaf $_ } |
        Select-Object -First 1
}

function Get-PinnedTools([string[]] $packages) {
    foreach ($package in $packages) {
        if ($package -notmatch '^(@[^/]+/)?([^@]+)@(.+)$') { continue }
        $name = $Matches[2]
        $tool = switch ($name) {
            "claude-code" { "claude" }
            default { $name }
        }
        [pscustomobject]@{ Package = $package; Tool = $tool; Version = $Matches[3] }
    }
}

# Under Windows PowerShell 5.1, a caller's `*>` redirect (ci-windows.ps1's
# Step) turns each native stderr line into an ErrorRecord, which "Stop" makes
# terminating — so npm's "npm notice" banner aborted a successful install.
# Native calls run under "Continue" and are judged by $LASTEXITCODE alone.
function Invoke-Native([scriptblock] $body) {
    $ErrorActionPreference = "Continue"
    & $body
}

# What each launcher currently reports, or $null if it is missing or unrunnable.
function Get-ReportedVersion([string] $tool) {
    $launcher = Resolve-Launcher $tool
    if (-not $launcher) { return $null }
    try {
        $reported = (Invoke-Native { & $launcher --version 2>&1 } | Out-String).Trim()
    } catch {
        return $null
    }
    if ($LASTEXITCODE -ne 0 -or -not $reported) { return $null }
    [pscustomobject]@{ Launcher = $launcher; Reported = $reported }
}

$pinned = @(Get-PinnedTools $Packages)

# Skip the install when every pin is already satisfied. npm rewrites the whole
# package tree, which fails with EBUSY/EPERM if any agent still has the native
# binary mapped — and on a dev box `just ci` is normally run with agents
# alive. A no-op install must not be the reason the gate cannot run. CI restores
# this prefix from a version-keyed cache, so it takes the same fast path.
$needsInstall = $false
foreach ($entry in $pinned) {
    $current = Get-ReportedVersion $entry.Tool
    if (-not $current -or $current.Reported -notmatch [regex]::Escape($entry.Version)) {
        $needsInstall = $true
    }
}

if ($needsInstall) {
    # npm rewrites only the launchers it owns (`claude`, `claude.cmd`,
    # `claude.ps1`) and leaves anything else in the prefix alone. Claude Code's
    # own installer has historically dropped a native `<tool>.exe` here, and it
    # outranks the shim npm is about to write in PATHEXT order — so one leftover
    # from an earlier pin silently takes over, and the resulting failure is a
    # version mismatch with nothing pointing at the stale file. Clear them first.
    foreach ($entry in $pinned) {
        foreach ($ext in @(".exe", ".com", ".bat")) {
            $stale = Join-Path $prefix "$($entry.Tool)$ext"
            if (Test-Path -PathType Leaf $stale) {
                Write-Output "removing stale launcher: $stale"
                Remove-Item -Force $stale
            }
        }
    }

    $npm = (Get-Command npm.cmd -ErrorAction Stop).Source
    Invoke-Native {
        & $npm install `
            --global `
            --prefix $prefix `
            --cache $cache `
            --no-audit `
            --no-fund `
            --no-update-notifier `
            "--allow-scripts=@anthropic-ai/claude-code" `
            --fetch-retries 5 `
            --fetch-retry-mintimeout 20000 `
            --fetch-retry-maxtimeout 120000 `
            --fetch-timeout 600000 `
            @Packages
    }
    if ($LASTEXITCODE -ne 0) {
        throw "npm install failed with exit code $LASTEXITCODE"
    }
}

# Verify the pin here rather than letting a real-tool test discover it: this
# script knows which versions it asked for and can name the file that answered,
# which a `found 2.1.185` panic 200 lines into a test cannot.
foreach ($entry in $pinned) {
    $current = Get-ReportedVersion $entry.Tool
    if (-not $current) {
        throw "installed $($entry.Package) but no runnable '$($entry.Tool)' launcher in $prefix"
    }
    if ($current.Reported -notmatch [regex]::Escape($entry.Version)) {
        throw "pinned $($entry.Package), but '$($current.Launcher)' reports '$($current.Reported)'"
    }
    Write-Output "$($entry.Tool) $($entry.Version) verified at $($current.Launcher)"
}

# npm's global executable directory is <prefix> on Windows and <prefix>/bin
# on Unix. Print it so callers can add the exact directory to PATH.
Write-Output $prefix
