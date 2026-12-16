# Installs shill from its release zip (shill-windows-x64.zip) for the current user.
#
#   powershell -ExecutionPolicy Bypass -File install-windows.ps1 -Zip shill-windows-x64.zip [-AddToPath] [-ClaudeCode] [-Antigravity] [-Mcp codex,gemini,claude]
#   powershell -ExecutionPolicy Bypass -File install-windows.ps1 -Uninstall
#
# - Unpacks to %LOCALAPPDATA%\Programs\shill (replacing an earlier install).
# - -AddToPath puts that folder on the user PATH (new terminals only).
# - -ClaudeCode points Claude Code's Bash tool at shill: CLAUDE_CODE_GIT_BASH_PATH (and
#   CLAUDE_CODE_USE_POWERSHELL_TOOL=0, so Bash is the shell tool) in the "env" of
#   ~\.claude\settings.json, merged with what is there; the old file is kept as .bak.
# - -Antigravity registers shill's MCP server in ~\.gemini\config\mcp_config.json and
#   background-job lifecycle hooks (`shill.exe --hook pre-invocation|stop`) in
#   ~\.gemini\config\hooks.json; old files are kept as .bak.
#   -AntigravityWaitBackground always|off explicitly sets agy's native bash_wait scheduling.
# - -Mcp registers shill's MCP server (`bash.exe --mcp`) with Codex CLI (~\.codex\config.toml),
#   Gemini CLI (~\.gemini\settings.json) and/or Claude Desktop
#   (%APPDATA%\Claude\claude_desktop_config.json): harnesses whose own shell is PowerShell,
#   and a chat client with none. (Claude Desktop reads it when it starts.)
#   Each tool call may take up to 11 minutes (shill caps wait_ms/timeout_ms at 10). Approval settings
#   are left to the client. The old file is kept as .bak.
# - -Uninstall removes the install folder and its user PATH entry.

param(
    [string] $Zip,
    [switch] $AddToPath,
    [switch] $ClaudeCode,
    [switch] $Antigravity,
    [ValidateSet('off', 'always')]
    [string] $AntigravityWaitBackground,
    [switch] $Uninstall,
    # codex, gemini, claude (Claude Desktop), comma-separated.
    [string[]] $Mcp = @(),
    # Overrides (for tests): where to install, and which client settings files to update.
    [string] $Destination = (Join-Path $env:LOCALAPPDATA 'Programs\shill'),
    [string] $SettingsFile = (Join-Path $HOME '.claude\settings.json'),
    [string] $CodexConfig = (Join-Path $HOME '.codex\config.toml'),
    [string] $GeminiSettings = (Join-Path $HOME '.gemini\settings.json'),
    [string] $ClaudeDesktopConfig = (Join-Path $env:APPDATA 'Claude\claude_desktop_config.json'),
    [string] $AntigravityMcpConfig = (Join-Path $HOME '.gemini\config\mcp_config.json'),
    [string] $AntigravityHooksConfig = (Join-Path $HOME '.gemini\config\hooks.json')
)

$ErrorActionPreference = 'Stop'
if ($AntigravityWaitBackground -and -not $Antigravity) { throw '-AntigravityWaitBackground requires -Antigravity' }

if ($Uninstall) {
    if (Test-Path $Destination) {
        Remove-Item -Recurse -Force $Destination
        "removed: $Destination"
    }
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($userPath) {
        $parts = @($userPath -split ';' | Where-Object { $_ -and ($_ -ine $Destination) })
        [Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User')
    }
    "uninstalled shill (any harness settings .bak files remain untouched)"
    exit 0
}

if (-not $Zip) { throw "-Zip is required unless -Uninstall is passed" }
# `-Mcp codex,gemini` arrives as one string through -File.
$Mcp = @($Mcp | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim().ToLower() } | Where-Object { $_ })
foreach ($m in $Mcp) { if ($m -notin 'codex', 'gemini', 'claude') { throw "-Mcp: unknown client '$m' (codex, gemini, claude)" } }
$dest = $Destination
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("shill-install-" + [Guid]::NewGuid())
Expand-Archive -Path $Zip -DestinationPath $tmp
$src = if (Test-Path (Join-Path $tmp 'shill\bash.exe')) {
    Join-Path $tmp 'shill'
} else {
    $tmp
}
if (-not (Test-Path (Join-Path $src 'bash.exe'))) { throw "no bash.exe in $Zip" }
if (Test-Path $dest) { Remove-Item -Recurse -Force $dest }
New-Item -ItemType Directory -Force (Split-Path $dest) | Out-Null
Move-Item $src $dest
Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
$bash = Join-Path $dest 'bash.exe'
# `shill` as a command: a hard link to bash.exe (the same program; the zip doesn't carry a
# second 27 MB copy), or a copy where the folder's volume has no hard links.
$shill = Join-Path $dest 'shill.exe'
if (-not (Test-Path $shill)) {
    try { New-Item -ItemType HardLink -Path $shill -Target $bash | Out-Null } catch { Copy-Item $bash $shill }
}
"installed: $bash ($(& $bash --version | Select-Object -First 1))"

if ($AddToPath) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @($userPath -split ';' | Where-Object { $_ })
    if ($parts -notcontains $dest) {
        [Environment]::SetEnvironmentVariable('Path', (@($dest) + $parts) -join ';', 'User')
        "added to the user PATH (new terminals): $dest"
    }
}

if ($ClaudeCode) {
    $file = $SettingsFile
    $dir = Split-Path $file
    New-Item -ItemType Directory -Force $dir | Out-Null
    $settings = if (Test-Path $file) {
        Copy-Item $file "$file.bak" -Force
        Get-Content -Raw $file | ConvertFrom-Json
    } else { [pscustomobject]@{} }
    if (-not $settings.PSObject.Properties['env']) {
        $settings | Add-Member -NotePropertyName env -NotePropertyValue ([pscustomobject]@{})
    }
    foreach ($kv in @(@('CLAUDE_CODE_GIT_BASH_PATH', $bash), @('CLAUDE_CODE_USE_POWERSHELL_TOOL', '0'))) {
        if ($settings.env.PSObject.Properties[$kv[0]]) { $settings.env.($kv[0]) = $kv[1] }
        else { $settings.env | Add-Member -NotePropertyName $kv[0] -NotePropertyValue $kv[1] }
    }
    # UTF-8 without a BOM: Windows PowerShell's `-Encoding utf8` writes one, and Node's
    # JSON.parse (Claude Code) rejects it.
    [IO.File]::WriteAllText($file, ($settings | ConvertTo-Json -Depth 32), (New-Object Text.UTF8Encoding $false))
    "Claude Code now uses shill as its Bash tool ($file; previous version in settings.json.bak)"
}

if ($Mcp -contains 'codex') {
    New-Item -ItemType Directory -Force (Split-Path $CodexConfig) | Out-Null
    $text = if (Test-Path $CodexConfig) { Copy-Item $CodexConfig "$CodexConfig.bak" -Force; Get-Content -Raw $CodexConfig } else { '' }
    # Replace an earlier [mcp_servers.shill] table (up to the next table), then append ours.
    $text = [regex]::Replace($text, '(?ms)^\[mcp_servers\.shill\]\r?\n.*?(?=^\[|\z)', '')
    $toml = "`n[mcp_servers.shill]`ncommand = '$bash'`nargs = [""--mcp""]`nstartup_timeout_sec = 30`ntool_timeout_sec = 660`nsupports_parallel_tool_calls = true`n"
    [IO.File]::WriteAllText($CodexConfig, $text.TrimEnd() + "`n" + $toml, (New-Object Text.UTF8Encoding $false))
    "Codex CLI: shill's MCP server added to $CodexConfig"
}

function Read-JsonSettings([string] $file) {
    if (-not (Test-Path -LiteralPath $file)) { return [pscustomobject]@{} }
    $settings = Get-Content -Raw -Encoding UTF8 -LiteralPath $file | ConvertFrom-Json
    if ($settings -isnot [pscustomobject]) { throw "Expected a JSON object in $file" }
    return $settings
}

$writeSequence = 0
function Write-JsonSettings([string] $file, $settings) {
    $file = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($file)
    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($file)) | Out-Null
    $script:writeSequence++
    $temp = "$file.$PID.$script:writeSequence.tmp"
    try {
        [IO.File]::WriteAllText($temp, ($settings | ConvertTo-Json -Depth 100), (New-Object Text.UTF8Encoding $false))
        if ([IO.File]::Exists($file)) { [IO.File]::Replace($temp, $file, "$file.bak") }
        else { [IO.File]::Move($temp, $file) }
    } finally { [IO.File]::Delete($temp) }
}

function Get-SettingsObject($parent, [string] $key) {
    if (-not $parent.PSObject.Properties[$key]) {
        $parent | Add-Member -NotePropertyName $key -NotePropertyValue ([pscustomobject]@{})
    }
    if ($parent.$key -isnot [pscustomobject]) { throw "Expected a JSON object for $key" }
    return $parent.$key
}

function Add-JsonMcpServer([string] $file, [hashtable] $extra, [switch] $Agy) {
    $settings = Read-JsonSettings $file
    $server = Get-SettingsObject (Get-SettingsObject $settings 'mcpServers') 'shill'
    $server | Add-Member -Force -NotePropertyName command -NotePropertyValue $bash
    if (-not $Agy -or $server.args -notcontains '--mcp') {
        $server | Add-Member -Force -NotePropertyName args -NotePropertyValue @('--mcp')
    }
    foreach ($k in $extra.Keys) { $server | Add-Member -Force -NotePropertyName $k -NotePropertyValue $extra[$k] }
    if ($Agy) {
        # Give a maximum-length wait time to return its result. Respect custom limits.
        if (-not $server.PSObject.Properties['timeoutSeconds'] -or $server.timeoutSeconds -eq 600) {
            $server | Add-Member -Force -NotePropertyName timeoutSeconds -NotePropertyValue 660
        }
        $tools = Get-SettingsObject $server 'tools'
        foreach ($name in 'bash', 'bash_wait', 'bash_snapshot', 'bash_output', 'bash_kill') {
            $tool = Get-SettingsObject $tools $name
            if (-not $tool.PSObject.Properties['eager']) {
                $tool | Add-Member -NotePropertyName eager -NotePropertyValue $true
            }
        }
        if ($AntigravityWaitBackground -or -not $tools.bash_wait.PSObject.Properties['background']) {
            $mode = if ($AntigravityWaitBackground) { $AntigravityWaitBackground.ToLowerInvariant() } else { 'always' }
            $tools.bash_wait | Add-Member -Force -NotePropertyName background -NotePropertyValue $mode
        }
    }
    Write-JsonSettings $file $settings
}

if ($Mcp -contains 'gemini') {
    Add-JsonMcpServer $GeminiSettings @{ timeout = 660000 }
    "Gemini CLI: shill's MCP server added to $GeminiSettings"
}

if ($Mcp -contains 'claude') {
    Add-JsonMcpServer $ClaudeDesktopConfig @{}
    "Claude Desktop: shill's MCP server added to $ClaudeDesktopConfig (restart Claude Desktop)"
}

if ($Antigravity) {
    $hooks = Read-JsonSettings $AntigravityHooksConfig
    $entry = Get-SettingsObject $hooks 'shill-background-jobs'
    foreach ($event in 'PreInvocation', 'Stop') {
        $action = if ($event -eq 'Stop') { 'stop' } else { 'pre-invocation' }
        $timeout = if ($event -eq 'Stop') { 260 } else { 10 }
        # The current group takes precedence when both registrations exist.
        $pattern = '^"?(?:[^"]*[\\/])?(?:bash|shill)\.exe"?\s+--hook\s+' + $action + '(?:\s+--wait-secs\s+(\d+))?\s*$'
        $command = $null
        foreach ($group in $entry, $hooks.'shill-async-jobs') {
            if (-not $group -or -not $group.PSObject.Properties[$event]) { continue }
            $keep = @()
            foreach ($hook in $group.$event) {
                if ($hook.type -ne 'command' -or $hook.command -notmatch $pattern) {
                    $keep += $hook
                } elseif (-not $command) {
                    $command = $hook
                    if ($Matches[1] -and $Matches[1] -ne '240') { $action += ' --wait-secs ' + $Matches[1] }
                }
            }
            if ($keep.Count) { $group.$event = $keep }
            else { $group.PSObject.Properties.Remove($event) }
        }
        if (-not $command) { $command = [pscustomobject]@{ type = 'command'; command = '' } }
        $command.command = '"{0}" --hook {1}' -f $shill, $action
        if (-not $command.PSObject.Properties['timeout'] -or $command.timeout -in 5, 250) {
            $command | Add-Member -Force -NotePropertyName timeout -NotePropertyValue $timeout
        }
        $commands = @($command)
        if ($entry.PSObject.Properties[$event]) { $commands += $entry.$event }
        $entry | Add-Member -Force -NotePropertyName $event -NotePropertyValue $commands
    }
    if ($hooks.'shill-async-jobs' -and -not @($hooks.'shill-async-jobs'.PSObject.Properties).Count) {
        $hooks.PSObject.Properties.Remove('shill-async-jobs')
    }
    Add-JsonMcpServer $AntigravityMcpConfig @{} -Agy
    Write-JsonSettings $AntigravityHooksConfig $hooks
    "Antigravity: MCP server ($AntigravityMcpConfig) and lifecycle hooks ($AntigravityHooksConfig) configured"
}
