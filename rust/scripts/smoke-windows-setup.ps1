param(
    [Parameter(Mandatory)][string]$ExtractedPackage,
    [Parameter(Mandatory)][string]$EvidenceFile
)
# Validate the JSON customers paste into their MCP client, not a hand-built command.
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$package = (Resolve-Path -LiteralPath $ExtractedPackage).Path
$evidence = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($EvidenceFile)
if ($package -notmatch ' ' -or $package -notmatch '[^\u0000-\u007f]') {
    throw 'Extract the test package to a path containing spaces and non-ASCII characters'
}
$working = Join-Path ([IO.Path]::GetTempPath()) ("fai setup smoke " + [Guid]::NewGuid().ToString('N'))
$state = Join-Path $working 'other cwd'
$config = Join-Path $working 'settings folder\config.toml'
$mods = Join-Path $working 'fixture mods'
$exe = Join-Path $package 'fai-setup.exe'
$oldPath = $env:PATH
$oldConsoleInput = [Console]::InputEncoding
$oldFai = @{}
$proc = $null
$utf8 = [Text.UTF8Encoding]::new($false)
[void](New-Item -ItemType Directory -Path $working,$state,$mods,(Split-Path -Parent $config) -Force)
Push-Location $state
try {
    $env:PATH = "$env:windir\System32;$env:windir"
    foreach ($var in @(Get-ChildItem Env: | Where-Object Name -Like 'FAI_*')) {
        $oldFai[$var.Name] = $var.Value
        Remove-Item "Env:$($var.Name)"
    }
    if (Get-Command python,python3,py -ErrorAction SilentlyContinue) { throw 'Python is still on PATH' }
    $out = & $exe --yes --copy --mods-dir $mods --config $config --mode character
    if ($LASTEXITCODE -ne 0) { throw 'Native setup failed' }
    $raw = $out -join [Environment]::NewLine
    $match = [regex]::Match($raw, '(?ms)^\{\s*"mcpServers"\s*:.*?^\}')
    if (!$match.Success) { throw 'Setup did not print MCP JSON' }
    $entry = ($match.Value | ConvertFrom-Json).mcpServers.factorio
    if ($entry.command -ne (Join-Path $package 'fai-mcp.exe') -or $entry.args.Count -ne 0 -or $entry.env.FAI_CONFIG -ne $config) {
        throw 'Setup did not emit the exact native MCP executable and config'
    }
    if (($entry.env.PSObject.Properties.Name -join ',') -ne 'FAI_CONFIG') {
        throw 'Generated MCP environment contains unexpected fields'
    }
    $installed = Get-Content -LiteralPath (Join-Path $mods 'factorio_ai_bridge\info.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($installed.version -ne '0.2.10') { throw 'Installed Mod does not match 0.2.10' }

    $psi = [Diagnostics.ProcessStartInfo]::new($entry.command)
    $psi.WorkingDirectory = $state
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.StandardOutputEncoding = $utf8
    foreach ($prop in $entry.env.PSObject.Properties) { $psi.EnvironmentVariables[$prop.Name] = [string]$prop.Value }
    [Console]::InputEncoding = $utf8
    $proc = [Diagnostics.Process]::Start($psi)
    function Invoke-SetupMcp([hashtable]$message) {
        $message.jsonrpc = '2.0'
        $payload = $utf8.GetBytes(($message | ConvertTo-Json -Depth 12 -Compress) + [char]10)
        $proc.StandardInput.BaseStream.Write($payload, 0, $payload.Length)
        $proc.StandardInput.BaseStream.Flush()
        if (!$message.ContainsKey('id')) { return }
        $line = $proc.StandardOutput.ReadLineAsync()
        if (!$line.Wait(15000) -or !$line.Result) { throw "MCP did not reply to $($message.method)" }
        $reply = $line.Result | ConvertFrom-Json
        if ($reply.id -ne $message.id -or $reply.error) { throw "Invalid MCP reply to $($message.method): $($line.Result)" }
        $reply.result
    }
    $init = Invoke-SetupMcp @{id=1;method='initialize';params=@{protocolVersion='2025-06-18';capabilities=@{};clientInfo=@{name='setup-smoke';version='1'}}}
    Invoke-SetupMcp @{method='notifications/initialized'}
    $catalog = (Invoke-SetupMcp @{id=2;method='tools/list'}).tools.name
    if ($catalog -notcontains 'world_observe' -or $catalog -notcontains 'plan_logistics') {
        throw 'MCP did not enumerate expected tools'
    }
    $proof = [ordered]@{native_setup=$true; mod=$installed.version; python_on_path=$false; distinct_cwd=$true;
        package_path_with_spaces_and_unicode=$true; program=$init.serverInfo.name; tools=$catalog.Count}
    [IO.File]::WriteAllText($evidence, ($proof | ConvertTo-Json), $utf8)
    $proof
} finally {
    if ($proc) {
        $proc.StandardInput.Close()
        if (!$proc.WaitForExit(5000)) { $proc.Kill(); [void]$proc.WaitForExit(5000) }
        $proc.Dispose()
    }
    Pop-Location
    $env:PATH = $oldPath
    [Console]::InputEncoding = $oldConsoleInput
    foreach ($key in $oldFai.Keys) { Set-Item "Env:$key" $oldFai[$key] }
    Remove-Item -LiteralPath $working -Recurse -Force
}

