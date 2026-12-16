# Run the real installer against disposable config files using the release zip.
param([Parameter(Mandatory)][string] $Zip)
$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ("shill-agy-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $root | Out-Null
try {
    $config = Join-Path $root 'mcp_config.json'
    $hooks = Join-Path $root 'hooks.json'
    $dest = Join-Path $root 'test install'
    $params = @{
        Zip = $Zip
        Destination = $dest
        Antigravity = $true
        AntigravityMcpConfig = $config
        AntigravityHooksConfig = $hooks
    }
    $installer = Join-Path $PSScriptRoot '..\scripts\install-windows.ps1'
    & $installer @params
    $server = (Get-Content -Raw $config | ConvertFrom-Json).mcpServers.shill
    if ($server.timeoutSeconds -ne 660 -or $server.tools.bash_wait.background -ne 'always' -or $server.tools.bash_snapshot.background) { throw 'Wrong wait defaults' }
    foreach ($name in 'bash','bash_wait','bash_snapshot','bash_output','bash_kill') {
        if ($server.tools.$name.eager -ne $true) { throw "Expected eager $name" }
    }
    Set-Content $config -Encoding UTF8 -Value @'
{"mcpServers":{"other":{"command":"ok"},"shill":{"command":"old","args":["--mcp"],"disabled":true,"env":{"A":"1"},"timeoutSeconds":600,"disabledTools":["bash_kill"],"tools":{"bash":{"eager":false},"bash_wait":{"background":"off"},"extra":{"eager":true}}}}}
'@
    Set-Content $hooks -Encoding UTF8 -Value @'
{"other":{"Stop":[]},"shill-async-jobs":{"PreInvocation":[{"type":"command","command":"D:\\old\\bash.exe --hook pre-invocation"}],"Stop":[{"type":"command","command":"D:\\old\\bash.exe --hook stop --wait-secs 240"}]},"shill-background-jobs":{"Stop":[{"type":"command","command":"custom"},{"type":"command","command":"\"D:\\old path\\shill.exe\" --hook stop"}]}}
'@
    & $installer @params
    $settings = Get-Content -Raw $config | ConvertFrom-Json
    $server = $settings.mcpServers.shill
    if ($server.command -ne "$dest\bash.exe" -or $server.args[0] -ne '--mcp' -or $server.timeoutSeconds -ne 660 -or
        !$server.disabled -or $server.env.A -ne '1' -or $server.disabledTools[0] -ne 'bash_kill' -or
        $server.tools.bash.eager -ne $false -or !$server.tools.extra.eager -or $server.tools.bash_wait.background -ne 'off' -or
        $settings.mcpServers.other.command -ne 'ok') { throw 'Lost MCP settings' }
    if ((Get-Content -Raw "$config.bak" | ConvertFrom-Json).mcpServers.shill.command -ne 'old' -or
        !(Get-Content -Raw "$hooks.bak" | ConvertFrom-Json).'shill-async-jobs') { throw 'Wrong backup' }
    $migrated = Get-Content -Raw $hooks | ConvertFrom-Json
    if ($migrated.'shill-async-jobs' -or $migrated.'shill-background-jobs'.Stop.Count -ne 2 -or
        $migrated.'shill-background-jobs'.Stop[1].command -ne 'custom') { throw 'Legacy group left behind' }
    Set-Content $hooks -Encoding UTF8 -Value @'
{"other":{"Stop":[]},"shill-async-jobs":{"Stop":[{"type":"command","command":"custom"},{"type":"command","command":"bash.exe --hook stop --wait-secs 90","timeout":100}],"OtherEvent":[]} }
'@
    $server.timeoutSeconds = 900
    $settings | ConvertTo-Json -Depth 20 | Set-Content $config -Encoding UTF8
    & $installer @params -AntigravityWaitBackground always
    & $installer @params
    $server = (Get-Content -Raw $config | ConvertFrom-Json).mcpServers.shill
    if ($server.timeoutSeconds -ne 900 -or $server.tools.bash_wait.background -ne 'always') { throw 'Lost custom wait settings' }
    $groups = Get-Content -Raw $hooks | ConvertFrom-Json
    $group = $groups.'shill-background-jobs'
    if ($groups.'shill-async-jobs'.Stop.Count -ne 1 -or !$groups.other -or $group.PreInvocation.Count -ne 1 -or
        $group.Stop.Count -ne 1 -or $groups.'shill-async-jobs'.Stop[0].command -ne 'custom' -or $group.Stop[0].timeout -ne 100 -or
        $group.Stop[0].command -ne ('"{0}\shill.exe" --hook stop --wait-secs 90' -f $dest)) { throw 'Hook migration failed' }
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
